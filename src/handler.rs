use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::app::{
    ActionContext, App, ArchiveAttempt, ConfirmAction, DialogState, ImportSource, Launch,
    LaunchKey, MessageKind, Overlay, Project, ProjectId, ProjectRename,
};
use crate::config::AppConfig;
use crate::external::linear::LinearProject;
use crate::external::{agent, browser, github, mux, tuicr};
use crate::global_config::ReloadResult;
use crate::input::Action;
use crate::text::count_of;
use crate::types::{
    AgentKind, Column, DeletedIssue, Issue, IssueDraft, IssueKind, LinkedGithubPr, LinkedLinear,
    PrImportSource,
};
use crate::undo::{self, Change, ColumnSnapshot, UndoEntry, UNDO_WINDOW};
use crate::worktree::{ForceRequired, Removal};

pub struct ActionChannels<'a> {
    pub action_tx: &'a mpsc::Sender<ActionResult>,
    pub pr_wake_tx: &'a mpsc::Sender<crate::github_poll::Wake>,
    pub linear_wake_tx: &'a mpsc::Sender<()>,
    pub backup_wake_tx: &'a mpsc::Sender<()>,
    pub git_wake_tx: &'a mpsc::Sender<()>,
    pub reload_tx: &'a mpsc::Sender<ReloadResult>,
}

/// A detected agent session id for a launched issue. Agent and kind are
/// captured at launch time: the id is stored under the agent that minted it,
/// and a kind change while detection was still polling means the session was
/// invalidated and must not be recorded.
pub struct LaunchedSession {
    pub agent: AgentKind,
    pub kind: IssueKind,
    pub session_id: String,
}

pub struct LaunchReport {
    pub key: LaunchKey,
    pub session: Option<LaunchedSession>,
    /// Set when the launch replaced a lost session but captured no new id, so
    /// the dead id is dropped instead of being retried on every launch.
    pub forget_lost_session: Option<AgentKind>,
    /// The one-time worktree setup ran, so the issue's `setup_ran` flag must
    /// be saved even if session-id detection failed.
    pub setup_ran: bool,
    /// The kind the launch ran as, when the issue owed its agent a kind
    /// brief: the launch started it in that role or resumed it with the
    /// brief, so unless the kind changed again nothing is owed any more.
    pub briefed_kind: Option<IssueKind>,
}

impl LaunchReport {
    fn failed(key: LaunchKey) -> Self {
        LaunchReport {
            key,
            session: None,
            forget_lost_session: None,
            setup_ran: false,
            briefed_kind: None,
        }
    }
}

#[derive(Default)]
pub struct ActionResult {
    pub message: String,
    pub message_kind: MessageKind,
    pub session_to_open: Option<String>,
    pub popup_title: Option<String>,
    pub launch: Option<LaunchReport>,
    /// If set, apply this prune outcome to the issues of `project_id`.
    pub prune_outcome: Option<(crate::app::ProjectId, crate::prune::PruneOutcome)>,
    /// Statuses for the prune dialog. Carries no message.
    pub prune_statuses: Option<(
        crate::app::ProjectId,
        std::collections::HashMap<String, crate::types::WorktreeStatus>,
    )>,
    /// Remove these issues only after their asynchronous session teardown
    /// succeeds.
    pub issues_to_delete: Vec<(ProjectId, String)>,
    /// Move these issues to Done and drop their worktrees only after their
    /// asynchronous teardown (session kill + teardown script + worktree
    /// removal) succeeds.
    pub issues_to_archive: Vec<(ProjectId, String)>,
    /// Archives that stopped short of removing the worktree but would go
    /// through with `--force`. The main loop asks before forcing them.
    pub force_archive_offers: Vec<(ProjectId, String, ForceRequired)>,
    pub lost_sessions: Option<LostSessions>,
    pub session_reset: Option<SessionReset>,
    /// This issue's live session was told about its new kind.
    pub kind_brief_delivered: Option<LaunchKey>,
}

/// An issue whose kind crossed the orchestrator boundary, for the thread
/// that tells its live session (`send_kind_brief`).
pub struct KindBrief {
    key: LaunchKey,
    issue: Issue,
    config: crate::config::AppConfig,
    /// The worktree the change unlinked, for the status bar.
    unlinked_worktree: Option<String>,
}

pub struct LostSessions {
    pub project_id: ProjectId,
    pub issue_id: String,
    pub sessions: BTreeMap<AgentKind, String>,
}

pub struct IssueEdit {
    pub project_id: ProjectId,
    pub dialog: DialogState,
    pub title: String,
    pub prompt: Option<String>,
}

const SESSION_RESETTING: &str = "Session is being reset, try again in a moment";
const QUIT_PROMPT: &str = "Quit bork? Agent sessions keep running (y/n)";

/// At quit: a reset whose kill already started would otherwise lose its edit.
/// Returns one line per edit that was dropped anyway, because the kill
/// failed or didn't finish in time.
pub fn finish_pending_session_resets(
    app: &mut App,
    action_rx: &mpsc::Receiver<ActionResult>,
    timeout: Duration,
) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    let mut dropped = Vec::new();
    while !app.session_resets.is_empty() {
        let wait = deadline.saturating_duration_since(Instant::now());
        let Ok(result) = action_rx.recv_timeout(wait) else {
            break;
        };
        let Some(reset) = result.session_reset else {
            continue;
        };
        if reset.edit.is_none() {
            dropped.push(dropped_edit(&reset.key.issue_id, &result.message));
        }
        finish_session_reset(app, reset);
    }
    let mut unfinished: Vec<&str> = app
        .session_resets
        .iter()
        .map(|key| key.issue_id.as_str())
        .collect();
    unfinished.sort_unstable();
    dropped.extend(
        unfinished
            .into_iter()
            .map(|issue_id| dropped_edit(issue_id, "Its session was still being reset at quit")),
    );
    dropped
}

fn dropped_edit(issue_id: &str, reason: &str) -> String {
    format!("The edit of {issue_id} was dropped. {reason}")
}

pub struct SessionReset {
    pub key: LaunchKey,
    pub session_name: String,
    /// The edit to apply now that the session is gone. `None` when the kill
    /// failed: the edit is dropped, so the old agent is never left running
    /// under an issue that says something else.
    pub edit: Option<Box<IssueEdit>>,
}

pub enum PostAction {
    None,
    OpenTmuxPopup {
        session_name: String,
        popup_title: String,
    },
    OpenEditor {
        initial_content: String,
    },
    SwitchProject {
        id: ProjectId,
    },
}

pub fn handle_action(
    app: &mut App,
    action: Action,
    ctx: &ActionContext,
    ch: &ActionChannels<'_>,
) -> PostAction {
    match app.overlay() {
        Overlay::Confirm(_) => {
            handle_confirm(app, action, ch.action_tx);
            PostAction::None
        }
        Overlay::Dialog(_) => handle_dialog(app, action, ctx, ch.action_tx),
        Overlay::Search => {
            handle_search(app, action, ctx);
            PostAction::None
        }
        Overlay::ImportPicker(_) => {
            handle_linear_picker(app, action, ctx, ch.linear_wake_tx, ch.pr_wake_tx);
            PostAction::None
        }
        Overlay::StackDetails(_) => handle_stack_details(app, action, ch),
        Overlay::LinkPicker(_) => {
            handle_link_picker(app, action, ctx);
            PostAction::None
        }
        Overlay::Help { .. } => {
            handle_help(app, action);
            PostAction::None
        }
        Overlay::DebugInspector(_) => {
            handle_debug_inspector(app, action);
            PostAction::None
        }
        Overlay::None => handle_normal(app, action, ctx, ch),
        Overlay::Sidebar => handle_sidebar(app, action),
        Overlay::SidebarRename(_) => {
            handle_sidebar_rename(app, action);
            PostAction::None
        }
        Overlay::PruneDialog(_) => {
            handle_prune_dialog(app, action, ch.action_tx);
            PostAction::None
        }
    }
}

/// Summarize a batch of browser-open attempts for the status bar. `noun` names
/// what was opened ("PR", "Linear issue"); `failures` holds one "label: error"
/// line per failed link. Partial failures report how many opened plus the
/// first failure, so the user knows not to retry the ones that worked.
fn summarize_open_links(
    noun: &str,
    total: usize,
    first_label: &str,
    failures: Vec<String>,
) -> ActionResult {
    let (message, message_kind) = if failures.is_empty() {
        let message = if total == 1 {
            format!("Opened {noun} {first_label}")
        } else {
            format!("Opened {total} {noun}s")
        };
        (message, MessageKind::Info)
    } else {
        let mut detail = failures[0].clone();
        if failures.len() > 1 {
            detail.push_str(&format!(" (+{} more failed)", failures.len() - 1));
        }
        let opened = total - failures.len();
        let message = if opened == 0 {
            format!("Failed to open {noun} {detail}")
        } else {
            format!("Opened {opened} of {total} {noun}s; {detail}")
        };
        (message, MessageKind::Error)
    };
    ActionResult {
        message,
        message_kind,
        ..Default::default()
    }
}

/// Report the result of a mark action: the new marked count, or a warning when
/// there was no issue under the cursor.
fn report_mark(app: &mut App, count: Option<usize>) {
    match count {
        Some(count) => app.set_message(format!("{} issues marked", count)),
        None => app.set_warning("No issue selected"),
    }
}

/// Run a column-move on the active project, record it for undo and report what
/// moved. `suffix` is appended to the bulk message (e.g. " to done").
fn bulk_move(app: &mut App, ctx: &ActionContext, suffix: &str, move_fn: fn(&mut Project) -> usize) {
    let p = app.context_project_mut(ctx);
    let was_bulk = !p.marked_issues.is_empty();
    let before = ColumnSnapshot::take(&p.issues);
    let moved = move_fn(p);
    p.mark_dirty();
    let changes = before.changes_since(&p.issues);
    let project_id = p.id();

    let label = if was_bulk {
        format!("Moved {}{}", count_of(moved, "marked issue"), suffix)
    } else if let [Change::Column { issue_id, to, .. }] = changes.as_slice() {
        format!("Moved {} to {}", issue_id, to)
    } else {
        return;
    };
    let undo_message = format!("{} · u to undo", label);
    if undo::record(
        &mut app.undo,
        UndoEntry::new(project_id, label.as_str(), changes),
    ) {
        app.show_message_for(undo_message, MessageKind::Info, UNDO_WINDOW);
    } else {
        app.set_message(label);
    }
}

/// Revert the last recorded action if it's still inside the undo window.
fn undo_last(app: &mut App) {
    let live = app
        .undo
        .take()
        .filter(|entry| entry.is_live(std::time::Instant::now()));
    let Some(entry) = live else {
        app.set_warning("Nothing to undo");
        return;
    };
    let Some(project) = app.find_project_mut(&entry.project_id) else {
        app.set_warning("Nothing to undo");
        return;
    };
    // Apply a CLI write from since the last poll first, so a restore, purge
    // or edit made there wins over the undo.
    project.merge_external_state_if_changed();
    let reverted = entry.revert(project);
    if reverted == 0 {
        app.set_warning("Couldn't undo, the issues changed since");
        return;
    }
    project.clamp_all_rows();
    project.mark_dirty();

    let mut message = format!("Undone: {}", entry.label);
    let skipped = entry.changes.len() - reverted;
    if skipped > 0 {
        message.push_str(&format!(" ({} skipped, changed since)", skipped));
    }
    app.set_message(message);
}

/// Start a session for every marked agentic issue in the context project,
/// skipping issues that aren't agentic, already run, or are already launching.
/// Clears the marks afterward.
fn start_marked_sessions(
    app: &mut App,
    ctx: &ActionContext,
    ch: &ActionChannels<'_>,
) -> PostAction {
    let project = app.context_project(ctx);
    let marked = project.marked_issue_indices();
    let startable: Vec<Issue> = marked
        .iter()
        .map(|&idx| &project.issues[idx])
        .filter(|issue| {
            issue.kind.is_agentic()
                && !project.is_session_alive(&issue.session_name(&project.config.project_name))
        })
        .cloned()
        .collect();
    let config = project.config.clone();

    let started = spawn_launches(app, ch, &ctx.project_id, startable, config, false);
    let skipped = marked.len() - started;
    app.context_project_mut(ctx).clear_marks();

    if started == 0 {
        app.set_warning("No marked issues could be started");
        return PostAction::None;
    }
    let mut message = format!("Starting {}", count_of(started, "marked session"));
    if skipped > 0 {
        message.push_str(&format!(" ({} skipped)", skipped));
    }
    app.set_message(message);
    PostAction::None
}

/// Append " (N marked issues had no X)" when some marked issues were skipped.
fn skipped_note(skipped: usize, missing: &str) -> String {
    if skipped == 0 {
        return String::new();
    }
    format!(" ({} had no {missing})", count_of(skipped, "marked issue"))
}

/// Open `pr_numbers` in the browser off the main thread. `note` is appended
/// to the summary message.
fn spawn_open_prs(
    app: &mut App,
    ch: &ActionChannels<'_>,
    main_worktree: std::path::PathBuf,
    pr_numbers: Vec<u32>,
    note: String,
) {
    app.begin_busy();
    if pr_numbers.len() == 1 {
        app.set_message("Opening PR...");
    } else {
        app.set_message(format!("Opening {} PRs...", pr_numbers.len()));
    }
    let tx = ch.action_tx.clone();

    thread::spawn(move || {
        // pr_url resolves the repo identity via gh (cached after the
        // first call), so it must run off the main thread.
        let mut failures = Vec::new();
        for num in &pr_numbers {
            let outcome = github::pr_url(&main_worktree, *num)
                .ok_or_else(|| {
                    "could not determine GitHub repo (is gh installed and authenticated?)"
                        .to_string()
                })
                .and_then(|url| browser::open_url(&url));
            if let Err(e) = outcome {
                failures.push(format!("#{num}: {e}"));
            }
        }
        let first_label = format!("#{}", pr_numbers[0]);
        let mut result = summarize_open_links("PR", pr_numbers.len(), &first_label, failures);
        result.message.push_str(&note);
        let _ = tx.send(result);
    });
}

fn open_stack_details(app: &mut App, ctx: &ActionContext, issue_id: String) {
    app.open_stack_details(crate::app::StackDetailsState {
        project_id: ctx.project_id.clone(),
        issue_id,
        selected: 0,
    });
    app.clear_message();
}

/// Open `(label, url)` links in the browser off the main thread. `noun`
/// names what is opened ("Linear issue"), `loading` is the status shown
/// meanwhile, and `note` is appended to the summary message.
fn spawn_open_links(
    app: &mut App,
    ch: &ActionChannels<'_>,
    noun: &'static str,
    loading: &'static str,
    links: Vec<(String, String)>,
    note: String,
) {
    app.begin_busy();
    app.set_message(loading);
    let tx = ch.action_tx.clone();

    thread::spawn(move || {
        let mut failures = Vec::new();
        for (label, url) in &links {
            if let Err(e) = browser::open_url(url) {
                failures.push(format!("{label}: {e}"));
            }
        }
        let mut result = summarize_open_links(noun, links.len(), &links[0].0, failures);
        result.message.push_str(&note);
        let _ = tx.send(result);
    });
}

/// Merge the per-issue results of a confirmed action into one. A single
/// result passes through untouched so one-issue actions keep their detailed
/// message; several are reported as `summary`, or as the failure count plus
/// the first failure.
fn combine_results(results: Vec<ActionResult>, summary: String) -> ActionResult {
    if results.len() == 1 {
        return results.into_iter().next().unwrap_or_default();
    }
    let total = results.len();
    let mut combined = ActionResult::default();
    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    for result in results {
        match result.message_kind {
            MessageKind::Error => failures.push(result.message),
            MessageKind::Warning => warnings.push(result.message),
            MessageKind::Info => {}
        }
        combined.issues_to_delete.extend(result.issues_to_delete);
        combined.issues_to_archive.extend(result.issues_to_archive);
        combined
            .force_archive_offers
            .extend(result.force_archive_offers);
    }
    match (failures.first(), warnings.first()) {
        (None, None) => combined.message = summary,
        (None, Some(first)) => {
            combined.message = format!("{summary}; {first}");
            combined.message_kind = MessageKind::Warning;
        }
        (Some(first), _) => {
            combined.message = format!("{} of {} failed; {}", failures.len(), total, first);
            combined.message_kind = MessageKind::Error;
        }
    }
    combined
}

/// Run `per_issue` for each confirmed issue, one after another on a
/// background thread (teardown scripts and worktree removals for one repo
/// shouldn't race), and report the combined result as e.g. "Deleted 3
/// issues". Issues are looked up by ID now, since the board can change while
/// the prompt is open. Clears the project's marks.
fn run_confirmed(
    app: &mut App,
    action_tx: &mpsc::Sender<ActionResult>,
    project_id: ProjectId,
    issue_ids: &[String],
    done: &'static str,
    noun: &'static str,
    per_issue: impl Fn(&AppConfig, &ProjectId, &Issue) -> ActionResult + Send + 'static,
) {
    let Some(project) = app.find_project_mut(&project_id) else {
        app.set_warning("Project no longer available");
        return;
    };
    project.clear_marks();
    let issues: Vec<Issue> = issue_ids
        .iter()
        .filter_map(|id| project.issues.iter().find(|issue| issue.id == *id))
        .cloned()
        .collect();
    let config = project.config.clone();
    if issues.is_empty() {
        if let [id] = issue_ids {
            app.set_warning(format!("{} is no longer on the board", id));
        } else {
            app.set_warning("The marked issues are no longer on the board");
        }
        return;
    }
    for issue in &issues {
        app.invalidate_launch(&project_id, &issue.id);
    }
    app.begin_busy();
    let tx = action_tx.clone();
    thread::spawn(move || {
        let results = issues
            .iter()
            .map(|issue| per_issue(&config, &project_id, issue))
            .collect();
        let summary = format!("{done} {}", count_of(issues.len(), noun));
        let _ = tx.send(combine_results(results, summary));
        // Archives only move their worktree into the trash. A no-op for the
        // other confirmed actions.
        crate::worktree::empty_trash(&config.project_root);
    });
}

/// Launch sessions for `issues` on one background thread, one after another,
/// sending a result per issue. Running them in sequence matters: agents that
/// detect their session id by diffing a global session list would otherwise
/// pick up a sibling launch's id. Issues already launching are skipped.
/// `open_popup` shows the session once it's up. Returns how many launches
/// were started.
fn spawn_launches(
    app: &mut App,
    ch: &ActionChannels<'_>,
    project_id: &ProjectId,
    issues: Vec<Issue>,
    config: AppConfig,
    open_popup: bool,
) -> usize {
    // Guard against double-launch: mux::session_exists inside the
    // launch thread is check-then-act, so a second keypress before
    // the first launch completes would race it.
    let launches: Vec<(LaunchKey, Issue)> = issues
        .into_iter()
        .map(|issue| (LaunchKey::new(project_id, &issue.id), issue))
        .filter(|(key, issue)| app.begin_launch(key.clone(), issue.popup_title(), open_popup))
        .collect();
    let started = launches.len();
    if started == 0 {
        return 0;
    }

    let tx = ch.action_tx.clone();
    thread::spawn(move || {
        for (key, issue) in launches {
            let panic_key = key.clone();
            // A panic in the launch path must still deliver a result,
            // otherwise the launch never ends: the spinner stays up and
            // every later launch of this issue is refused until restart.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                launch_and_report(key, issue, config.clone())
            }))
            .unwrap_or_else(|_| ActionResult {
                message: "Launch failed unexpectedly (internal panic)".to_string(),
                message_kind: MessageKind::Error,
                launch: Some(LaunchReport::failed(panic_key)),
                ..Default::default()
            });
            let _ = tx.send(result);
        }
    });

    started
}

/// A launch that was invalidated records nothing. Returns the popup title
/// when the session should be shown now.
pub fn finish_launch(app: &mut App, report: LaunchReport, started: bool) -> Option<String> {
    let Some(Launch::Running {
        popup_title,
        open_popup,
    }) = app.finish_launch(&report.key)
    else {
        return None;
    };
    let project = app.find_project_mut(&report.key.project_id)?;
    let issue = project
        .issues
        .iter_mut()
        .find(|issue| issue.id == report.key.issue_id)?;

    let mut changed = false;
    // Recorded independently of session detection: the setup script ran even
    // when the id was never captured, and it must not run a second time.
    if report.setup_ran && !issue.setup_ran {
        issue.setup_ran = true;
        changed = true;
    }
    if issue.kind_brief_pending && report.briefed_kind == Some(issue.kind) {
        issue.kind_brief_pending = false;
        changed = true;
    }
    if let Some(launched) = report.session {
        if issue.accepts_launch_result(launched.kind, launched.agent) {
            issue.sessions.insert(launched.agent, launched.session_id);
            changed = true;
        }
    }
    if let Some(agent) = report.forget_lost_session {
        if issue.agent_kind == agent {
            issue.forget_session(agent);
            changed = true;
        }
    }
    if started && issue.column == Column::Todo {
        issue.column = Column::InProgress;
        changed = true;
    }
    if changed {
        project.mark_dirty();
    }
    (started && open_popup).then_some(popup_title)
}

fn handle_normal(
    app: &mut App,
    action: Action,
    ctx: &ActionContext,
    ch: &ActionChannels<'_>,
) -> PostAction {
    if action == Action::OpenReviewPR {
        if let Some(issue) = app.context_project(ctx).selected_issue().cloned() {
            let several_prs = app
                .context_project(ctx)
                .detail_open_numbers(&issue)
                .is_ok_and(|numbers| numbers.len() > 1);
            if issue.github_stack.is_some() || several_prs {
                return open_pr_group(app, action, ctx, &issue, ch);
            }
        }
    }
    match action {
        Action::ExpandStack => {
            let project = app.context_project(ctx);
            let Some(issue) = project.selected_issue() else {
                return PostAction::None;
            };
            if issue.github_stack.is_some()
                && (project.live.gh_missing || project.live.stacks_unsupported)
            {
                return PostAction::None;
            }
            if issue.has_pr() {
                let issue_id = issue.id.clone();
                open_stack_details(app, ctx, issue_id);
            } else {
                app.set_message("Attach a stack with Ctrl+s in the GitHub picker");
            }
            PostAction::None
        }
        Action::Quit => {
            app.start_confirm(QUIT_PROMPT.to_string(), ConfirmAction::Quit);
            PostAction::None
        }
        Action::CloseWindow => {
            app.start_confirm(
                "Close the bork window? (y/n)".to_string(),
                ConfirmAction::CloseWindow,
            );
            PostAction::None
        }

        Action::MoveUp => {
            app.context_project_mut(ctx).move_selection_up();
            PostAction::None
        }
        Action::MoveDown => {
            app.context_project_mut(ctx).move_selection_down();
            PostAction::None
        }
        Action::JumpColumnLeft => {
            app.context_project_mut(ctx).jump_column_left();
            PostAction::None
        }
        Action::JumpColumnRight => {
            app.context_project_mut(ctx).jump_column_right();
            PostAction::None
        }

        Action::ScrollToTop => {
            app.context_project_mut(ctx).scroll_to_top();
            PostAction::None
        }
        Action::ScrollToBottom => {
            app.context_project_mut(ctx).scroll_to_bottom();
            PostAction::None
        }

        Action::MoveIssueRight => {
            bulk_move(app, ctx, "", Project::move_issue_right);
            PostAction::None
        }
        Action::MoveIssueLeft => {
            bulk_move(app, ctx, "", Project::move_issue_left);
            PostAction::None
        }
        Action::MoveIssueUp => {
            let p = app.context_project_mut(ctx);
            p.move_issue_up();
            p.mark_dirty();
            PostAction::None
        }
        Action::MoveIssueDown => {
            let p = app.context_project_mut(ctx);
            p.move_issue_down();
            p.mark_dirty();
            PostAction::None
        }
        Action::MoveToDone => {
            bulk_move(app, ctx, " to done", Project::move_to_done);
            PostAction::None
        }
        Action::MoveToTodo => {
            bulk_move(app, ctx, " to todo", Project::move_to_todo);
            PostAction::None
        }

        Action::Undo => {
            undo_last(app);
            PostAction::None
        }

        Action::ToggleMark => {
            let count = app.context_project_mut(ctx).toggle_mark();
            report_mark(app, count);
            PostAction::None
        }
        Action::MarkLinkedComponent => {
            let count = app.context_project_mut(ctx).mark_linked_component();
            report_mark(app, count);
            PostAction::None
        }

        Action::KillSession => {
            let project = app.context_project(ctx);
            let targets = project.target_issues();
            let alive: Vec<&Issue> = targets
                .iter()
                .copied()
                .filter(|issue| {
                    project.is_session_alive(&issue.session_name(&project.config.project_name))
                })
                .collect();
            let message = match alive.as_slice() {
                [] if targets.len() > 1 => {
                    app.set_warning("No marked issues have an active session");
                    return PostAction::None;
                }
                [] => {
                    app.set_warning("No active session to kill");
                    return PostAction::None;
                }
                [issue] if targets.len() == 1 => format!(
                    "Kill session '{}'? (y/n)",
                    issue.session_name(&project.config.project_name)
                ),
                _ => format!(
                    "Kill {}?{} (y/n)",
                    count_of(alive.len(), "session"),
                    skipped_note(targets.len() - alive.len(), "active session")
                ),
            };
            let issue_ids = alive.iter().map(|issue| issue.id.clone()).collect();
            app.start_confirm(
                message,
                ConfirmAction::KillSession {
                    issue_ids,
                    project_id: ctx.project_id.clone(),
                },
            );
            PostAction::None
        }

        Action::CreateIssue => {
            app.open_dialog(ctx);
            PostAction::None
        }

        Action::AddIssue => {
            let column = app.context_project(ctx).cursor.column;
            app.open_dialog_in_column(column, ctx);
            PostAction::None
        }

        Action::EditIssue => {
            let Some(idx) = app.context_project(ctx).selected_issue_index() else {
                return PostAction::None;
            };
            let issue = app.context_project(ctx).issues[idx].clone();
            open_edit_dialog(app, ch.action_tx, &issue, idx, ctx);
            PostAction::None
        }

        Action::DeleteIssue => {
            let project = app.context_project(ctx);
            let issues = project.target_issues();
            let Some(message) = delete_confirm_message(project, &issues) else {
                return PostAction::None;
            };
            let issue_ids = issues.iter().map(|issue| issue.id.clone()).collect();
            app.start_confirm(
                message,
                ConfirmAction::DeleteIssue {
                    issue_ids,
                    project_id: ctx.project_id.clone(),
                },
            );
            PostAction::None
        }

        Action::ArchiveIssue => {
            let project = app.context_project(ctx);
            let issues = project.target_issues();
            let message = match issues.as_slice() {
                [] => return PostAction::None,
                [issue] => {
                    let detail = if issue.worktree.is_some() {
                        "kill session, run teardown, remove worktree"
                    } else {
                        "kill session, move to Done"
                    };
                    format!("Archive {}: {}? ({}) (y/n)", issue.id, issue.title, detail)
                }
                _ => format!(
                    "Archive {}? (kill sessions, run teardown, remove worktrees) (y/n)",
                    count_of(issues.len(), "issue")
                ),
            };
            let issue_ids = issues.iter().map(|issue| issue.id.clone()).collect();
            app.start_confirm(
                message,
                ConfirmAction::ArchiveIssue {
                    issue_ids,
                    project_id: ctx.project_id.clone(),
                    attempt: ArchiveAttempt::First,
                },
            );
            PostAction::None
        }

        Action::OpenLinearPicker => {
            app.open_import_picker(ctx);
            PostAction::None
        }

        Action::OpenPruneDialog => {
            app.open_prune_dialog(ctx);
            load_prune_statuses(app, ch.action_tx);
            PostAction::None
        }
        Action::ToggleLinkFilter => {
            app.toggle_link_filter(ctx);
            PostAction::None
        }
        Action::ToggleRollUp => {
            match app.context_project_mut(ctx).toggle_roll_up() {
                Ok(message) => app.set_message(message),
                Err(reason) => app.set_warning(reason),
            }
            PostAction::None
        }
        Action::ToggleAttentionFilter => {
            app.toggle_attention_filter();
            PostAction::None
        }
        Action::ToggleCollapseDone => {
            app.toggle_collapse_done();
            PostAction::None
        }
        Action::OpenLinkPicker => {
            app.open_link_picker(ctx);
            PostAction::None
        }

        Action::ShowHelp => {
            app.open_help();
            PostAction::None
        }

        Action::ToggleSidebar => {
            app.open_sidebar();
            let known = app.known_project_roots();
            let tx = ch.reload_tx.clone();
            thread::spawn(move || {
                let result = crate::global_config::discover_new_projects(known);
                let _ = tx.send(result);
            });
            PostAction::None
        }

        Action::NextSwimlane => {
            app.focus_swimlane(app.focused_swimlane + 1);
            PostAction::None
        }
        Action::PrevSwimlane => {
            if let Some(lane) = app.focused_swimlane.checked_sub(1) {
                app.focus_swimlane(lane);
            }
            PostAction::None
        }

        Action::OpenTerminal => {
            let session_name = format!("{}-terminal", app.context_project(ctx).config.project_name);
            let popup_title = "Terminal".to_string();

            if app.context_project(ctx).is_session_alive(&session_name) {
                return PostAction::OpenTmuxPopup {
                    session_name,
                    popup_title,
                };
            }

            app.begin_busy();
            app.set_message("Opening terminal...");
            let tx = ch.action_tx.clone();
            let project_root = app.context_project(ctx).config.project_root.clone();

            thread::spawn(move || {
                let result = match mux::create_session(&session_name, &project_root) {
                    Ok(()) => ActionResult {
                        message: format!("Terminal session '{}' ready", session_name),
                        session_to_open: Some(session_name),
                        popup_title: Some(popup_title),
                        ..Default::default()
                    },
                    Err(e) => ActionResult {
                        message: format!("Failed to open terminal: {e}"),
                        message_kind: MessageKind::Error,
                        ..Default::default()
                    },
                };
                let _ = tx.send(result);
            });

            PostAction::None
        }

        Action::StartSession if !app.context_project(ctx).marked_issues.is_empty() => {
            start_marked_sessions(app, ctx, ch)
        }
        Action::OpenSession | Action::StartSession => {
            let open_popup = action == Action::OpenSession;

            let Some(idx) = app.context_project(ctx).selected_issue_index() else {
                return PostAction::None;
            };
            let issue = app.context_project(ctx).issues[idx].clone();

            if !issue.kind.is_agentic() {
                open_edit_dialog(app, ch.action_tx, &issue, idx, ctx);
                return PostAction::None;
            }

            // Before the live-session check: the session being killed still
            // counts as alive until the next poll.
            if app
                .session_resets
                .contains(&LaunchKey::new(&ctx.project_id, &issue.id))
            {
                app.set_message(SESSION_RESETTING);
                return PostAction::None;
            }

            let session_name = issue.session_name(&app.context_project(ctx).config.project_name);
            let popup_title = issue.popup_title();

            if app.context_project(ctx).is_session_alive(&session_name) {
                if open_popup {
                    return PostAction::OpenTmuxPopup {
                        session_name,
                        popup_title,
                    };
                }
                app.set_message("Session already running");
                return PostAction::None;
            }

            let config = app.context_project(ctx).config.clone();
            let started = spawn_launches(app, ch, &ctx.project_id, vec![issue], config, open_popup);
            if started == 0 {
                app.set_message("Session launch already in progress");
                return PostAction::None;
            }

            app.set_message(if open_popup {
                "Launching session..."
            } else {
                "Starting session..."
            });

            PostAction::None
        }

        Action::OpenReview | Action::OpenReviewPR => {
            if !app.tools.tuicr {
                return PostAction::None;
            }
            let Some(issue) = app.context_project(ctx).selected_issue() else {
                return PostAction::None;
            };
            let Some(wt) = issue.worktree.clone() else {
                app.set_warning("No worktree assigned");
                return PostAction::None;
            };
            let session_name = issue.session_name(&app.context_project(ctx).config.project_name);
            let session_alive = app.context_project(ctx).is_session_alive(&session_name);
            let pr = if action == Action::OpenReviewPR {
                match app.context_project(ctx).detail_open_numbers(issue) {
                    Ok(numbers) => numbers.first().copied(),
                    Err(message) => {
                        app.set_warning(message);
                        return PostAction::None;
                    }
                }
            } else {
                None
            };
            let popup_title = issue.popup_title();
            let worktree_path = app.context_project(ctx).config.project_root.join(&wt);
            let tx = ch.action_tx.clone();
            app.begin_busy();
            app.set_message(match (session_alive, pr) {
                (true, Some(number)) => format!("Opening tuicr on PR #{number}..."),
                (true, None) => "Opening tuicr...".to_string(),
                (false, Some(number)) => format!("Starting tuicr session on PR #{number}..."),
                (false, None) => "Starting tuicr session...".to_string(),
            });

            thread::spawn(move || {
                let outcome = if session_alive {
                    tuicr::open_in_session(&session_name, &worktree_path, pr)
                } else {
                    tuicr::launch_review_session(&session_name, &worktree_path, pr)
                };
                let result = match outcome {
                    Ok(()) => ActionResult {
                        message: "tuicr ready".to_string(),
                        session_to_open: Some(session_name),
                        popup_title: Some(popup_title),
                        ..Default::default()
                    },
                    Err(e) => ActionResult {
                        message: format!("Failed to open tuicr: {e}"),
                        message_kind: MessageKind::Error,
                        ..Default::default()
                    },
                };
                let _ = tx.send(result);
            });

            PostAction::None
        }

        Action::SyncPRs => {
            let _ = ch.pr_wake_tx.send(crate::github_poll::Wake::Refresh);
            app.set_message("Syncing PRs...");
            PostAction::None
        }

        Action::BackupNow => {
            if !app.backup_manual_pending {
                if ch.backup_wake_tx.send(()).is_ok() {
                    app.backup_manual_pending = true;
                    app.begin_busy();
                } else {
                    app.set_error(crate::backup::schedule::WORKER_STOPPED);
                }
            }
            PostAction::None
        }

        Action::PullBase => {
            let main_dir = app.context_project(ctx).config.project_root.join("main");

            app.begin_busy();
            app.set_message("Pulling the main checkout...");
            let tx = ch.action_tx.clone();
            let git_wake_tx = ch.git_wake_tx.clone();

            thread::spawn(move || {
                let outcome = crate::external::git::pull_base(&main_dir);
                // Refresh the behind-count (and worktree statuses) right away
                // rather than waiting out the poll interval.
                let _ = git_wake_tx.send(());
                let result = match outcome {
                    Ok(message) => ActionResult {
                        message,
                        ..Default::default()
                    },
                    Err(message) => ActionResult {
                        message,
                        message_kind: MessageKind::Warning,
                        ..Default::default()
                    },
                };
                let _ = tx.send(result);
            });

            PostAction::None
        }

        // One PR opens straight away; several open the picker, so `o` never
        // floods the browser. `O` is the deliberate "open them all".
        Action::OpenPR => {
            let project = app.context_project(ctx);
            let Some(issue) = project.selected_issue() else {
                return PostAction::None;
            };
            let stack_usable = issue.github_stack.is_some()
                && !project.live.gh_missing
                && !project.live.stacks_unsupported;
            if stack_usable || project.detail_members(issue).len() > 1 {
                let issue_id = issue.id.clone();
                open_stack_details(app, ctx, issue_id);
                return PostAction::None;
            }
            match project.open_pr_numbers(issue) {
                Ok(numbers) => {
                    let main_worktree = project.config.project_root.join("main");
                    spawn_open_prs(app, ch, main_worktree, numbers, String::new());
                }
                Err(message) => app.set_warning(message),
            }
            PostAction::None
        }

        Action::OpenAllPRs => {
            let project = app.context_project(ctx);
            let issues = project.target_issues();
            let mut numbers: Vec<u32> = Vec::new();
            let mut failures = Vec::new();
            for issue in &issues {
                match project.open_pr_numbers(issue) {
                    Ok(found) => {
                        for number in found {
                            if !numbers.contains(&number) {
                                numbers.push(number);
                            }
                        }
                    }
                    Err(message) => failures.push(message),
                }
            }
            if numbers.is_empty() {
                match failures.as_slice() {
                    [] => {}
                    [message] => app.set_warning(*message),
                    _ => app.set_warning("No PRs found for the marked issues"),
                }
                return PostAction::None;
            }
            let main_worktree = project.config.project_root.join("main");
            let note = skipped_note(failures.len(), "PR");
            spawn_open_prs(app, ch, main_worktree, numbers, note);
            PostAction::None
        }

        Action::OpenLinear => {
            let project = app.context_project(ctx);
            let issues = project.target_issues();
            let mut links: Vec<(String, String)> = Vec::new();
            let mut skipped = 0;
            let mut unresolved: Option<&str> = None;
            for issue in &issues {
                if issue.linear_links.is_empty() {
                    skipped += 1;
                }
                for link in &issue.linear_links {
                    let Some(url) = project.linear_url(link) else {
                        unresolved.get_or_insert(&link.identifier);
                        continue;
                    };
                    if !links.iter().any(|(_, known)| *known == url) {
                        links.push((link.identifier.clone(), url));
                    }
                }
            }
            if links.is_empty() {
                if let Some(identifier) = unresolved {
                    app.set_warning(format!(
                        "No Linear URL known for {identifier}; re-attach it from the picker"
                    ));
                    return PostAction::None;
                }
                match issues.len() {
                    0 => {}
                    1 => app.set_warning("No Linear issue linked"),
                    _ => app.set_warning("No Linear issues linked to the marked issues"),
                }
                return PostAction::None;
            }
            spawn_open_links(
                app,
                ch,
                "Linear issue",
                "Opening Linear...",
                links,
                skipped_note(skipped, "Linear link"),
            );
            PostAction::None
        }

        Action::AssignWorktree => {
            let Some(idx) = app.context_project(ctx).selected_issue_index() else {
                return PostAction::None;
            };
            if let Some(old) = app.context_project_mut(ctx).issues[idx].worktree.take() {
                app.set_message(format!("Cleared worktree '{old}', re-detecting..."));
            } else {
                app.set_message("No worktree assigned, re-detecting...");
            }
            if app.context_project_mut(ctx).auto_assign_worktrees() {
                if let Some(wt) = app.context_project(ctx).issues[idx].worktree.as_ref() {
                    app.set_message(format!("Assigned worktree: {wt}"));
                }
            }
            let _ = ch.git_wake_tx.send(());
            app.context_project_mut(ctx).mark_dirty();
            PostAction::None
        }

        Action::SearchStart => {
            app.start_search();
            PostAction::None
        }

        Action::ClearSearch => {
            app.clear_search(ctx);
            PostAction::None
        }

        Action::DebugReset => {
            if !app.context_project(ctx).config.debug {
                return PostAction::None;
            }
            app.should_quit = true;
            PostAction::None
        }

        Action::DebugInspect => {
            if !app.context_project(ctx).config.debug {
                return PostAction::None;
            }
            let Some(issue) = app.context_project(ctx).selected_issue().cloned() else {
                app.set_warning("No issue selected");
                return PostAction::None;
            };
            let json = serde_json::to_string_pretty(&issue).unwrap_or_else(|e| format!("{e}"));
            app.open_debug_inspector(json);
            PostAction::None
        }

        _ => PostAction::None,
    }
}

fn handle_search(app: &mut App, action: Action, ctx: &ActionContext) {
    match action {
        Action::SearchChar(c) => app.search_push_char(c, ctx),
        Action::SearchBackspace => app.search_delete_char(ctx),
        Action::SearchConfirm => app.close_overlay(),
        Action::SearchCancel => app.cancel_search(),
        _ => {}
    }
}

fn handle_help(app: &mut App, action: Action) {
    if action == Action::CloseHelp {
        app.close_overlay();
    }
}

fn handle_debug_inspector(app: &mut App, action: Action) {
    let Some(inspector) = app.debug_inspector_mut() else {
        return;
    };
    match action {
        Action::DebugInspectorClose => app.close_overlay(),
        Action::DebugInspectorScrollDown => {
            // Stop at the last line, or scrolling back up would first have
            // to undo every key pressed past the end.
            inspector.scroll = (inspector.scroll + 1).min(inspector.last_line());
        }
        Action::DebugInspectorScrollUp => {
            inspector.scroll = inspector.scroll.saturating_sub(1);
        }
        Action::DebugInspectorScrollTop => {
            inspector.scroll = 0;
        }
        Action::DebugInspectorScrollBottom => {
            inspector.scroll = inspector.last_line();
        }
        _ => {}
    }
}

fn handle_dialog(
    app: &mut App,
    action: Action,
    ctx: &ActionContext,
    action_tx: &mpsc::Sender<ActionResult>,
) -> PostAction {
    let on_linear = app.dialog().is_some_and(|d| d.is_on_linear_field());
    let on_linear_project = app.dialog().is_some_and(|d| d.is_on_linear_project_field());
    let on_github = app.dialog().is_some_and(|d| d.is_on_github_field());

    if matches!(action, Action::DialogBackspace | Action::DialogDelete) {
        if let Some(dialog) = app.dialog_mut().filter(|d| d.is_on_agent_field()) {
            dialog.forgotten_sessions.insert(dialog.agent_kind);
            return PostAction::None;
        }
    }

    if on_linear {
        match action {
            Action::DialogChar(' ') => {
                app.open_attach_picker(ImportSource::Linear, ctx);
                return PostAction::None;
            }
            Action::DialogBackspace | Action::DialogDelete => {
                if let Some(dialog) = app.dialog_mut() {
                    if dialog.linear_issues.is_empty() {
                        dialog.linear_detached = true;
                    } else {
                        dialog.linear_issues.pop();
                        if dialog.linear_issues.is_empty() {
                            dialog.linear_detached = true;
                        }
                    }
                }
                return PostAction::None;
            }
            Action::DialogChar(_) => return PostAction::None,
            _ => {}
        }
    }

    if on_linear_project {
        match action {
            Action::DialogChar(' ') => {
                // Without loaded projects the picker would fall back to
                // another tab, and Enter would attach the wrong kind of link.
                let live = &app.context_project(ctx).live;
                if live.linear_projects.is_empty() {
                    let warning = match &live.linear_error {
                        Some(error) => format!("Linear projects unavailable: {error}"),
                        None => "No Linear projects loaded yet".to_string(),
                    };
                    app.set_warning(warning);
                    return PostAction::None;
                }
                app.open_attach_picker(ImportSource::LinearProject, ctx);
                return PostAction::None;
            }
            Action::DialogBackspace | Action::DialogDelete => {
                if let Some(dialog) = app.dialog_mut() {
                    dialog.linear_projects.pop();
                    dialog.linear_projects_edited = true;
                }
                return PostAction::None;
            }
            Action::DialogChar(_) => return PostAction::None,
            _ => {}
        }
    }

    if on_github {
        match action {
            Action::DialogChar(' ') => {
                app.open_attach_picker(ImportSource::GitHub, ctx);
                return PostAction::None;
            }
            Action::DialogBackspace | Action::DialogDelete => {
                if let Some(dialog) = app.dialog_mut() {
                    if dialog.github_stack.take().is_some() {
                        return PostAction::None;
                    }
                    if dialog.github_prs.is_empty() {
                        dialog.github_pr_cleared = true;
                    } else {
                        dialog.github_prs.pop();
                        if dialog.github_prs.is_empty() {
                            dialog.github_pr_cleared = true;
                        }
                    }
                }
                return PostAction::None;
            }
            Action::DialogChar(_) => return PostAction::None,
            _ => {}
        }
    }

    match action {
        Action::DialogSubmit => {
            submit_dialog(app, ctx, action_tx);
            return PostAction::None;
        }
        Action::DialogCancel => {
            app.close_overlay();
            return PostAction::None;
        }
        Action::DialogNextField => {
            if let Some(dialog) = app.dialog_mut() {
                dialog.next_field();
            }
            return PostAction::None;
        }
        Action::DialogOpenEditor => {
            let Some(dialog) = app.dialog() else {
                return PostAction::None;
            };
            return PostAction::OpenEditor {
                initial_content: dialog.prompt_text(),
            };
        }
        _ => {}
    }

    let Some(dialog) = app.dialog_mut() else {
        return PostAction::None;
    };

    match action {
        Action::DialogChar(c) => dialog.push_char(c),
        Action::DialogBackspace => dialog.delete_char(),
        Action::DialogDelete => dialog.delete_char_forward(),
        Action::DialogMoveLeft => dialog.move_cursor_left(),
        Action::DialogMoveRight => dialog.move_cursor_right(),
        Action::DialogMoveStart => dialog.move_cursor_start(),
        Action::DialogMoveEnd => dialog.move_cursor_end(),
        Action::DialogDeleteWord => dialog.delete_word_backward(),
        Action::DialogClearToStart => dialog.clear_to_start(),
        Action::DialogPromptKey(key_event) => {
            dialog.prompt.input(key_event);
        }
        Action::DialogPrevField => dialog.prev_field(),
        _ => {}
    }

    PostAction::None
}

/// The issue an edit is for, by id rather than the index captured when the
/// dialog opened: background merges can reorder or remove issues while it is
/// up, and a stale index would edit (and kill the session of) another issue.
fn edited_issue_index(project: &Project, edit: &IssueEdit) -> Option<usize> {
    let id = edit.dialog.editing_issue_id.as_deref()?;
    crate::ops::find_issue_index(&project.issues, id).ok()
}

/// How an edit changes the issue's session, from the issue as it is now.
struct SessionChange {
    crossed_orchestrator_boundary: bool,
    agent_changed: bool,
    /// Sessions to forget that are still stored, so the message doesn't
    /// claim a reset a background change already made.
    forgotten: Vec<AgentKind>,
    /// A live session would otherwise be re-attached with the old agent's
    /// process or a forgotten conversation. A kind change keeps it.
    kills_session: bool,
}

impl SessionChange {
    fn of(issue: &Issue, dialog: &DialogState) -> Self {
        let crossed_orchestrator_boundary = issue.crosses_orchestrator_boundary(dialog.kind);
        let agent_changed = picker_moved(dialog) && dialog.agent_kind != issue.agent_kind;
        let forgotten: Vec<AgentKind> = dialog
            .forgotten_sessions
            .iter()
            .copied()
            .filter(|agent| issue.sessions.contains_key(agent))
            .collect();
        // An agent switch already kills; otherwise only forgetting the
        // current agent's session does.
        let current_session_forgotten = forgotten
            .iter()
            .any(|agent| issue.forgetting_kills_session(*agent));
        SessionChange {
            kills_session: agent_changed || current_session_forgotten,
            crossed_orchestrator_boundary,
            agent_changed,
            forgotten,
        }
    }
}

/// Only apply the dialog's agent when the user actually moved the picker. An
/// untouched picker's value can be wrong two ways: a normalized fallback for
/// an unavailable stored agent, or stale against a concurrent CLI agent
/// change. Silently writing it back would flip the issue while the live
/// session keeps running the real agent's process.
fn picker_moved(dialog: &DialogState) -> bool {
    dialog.agent_kind != dialog.initial_agent_kind
}

/// Save an edit of an existing issue. One that changes the issue's session
/// first kills the live session on a background thread, and is applied when
/// that succeeded (`finish_session_reset`): a failed kill must not leave an
/// untracked old agent running under the edited issue.
fn submit_edit(app: &mut App, action_tx: &mpsc::Sender<ActionResult>, edit: IssueEdit) {
    let Some(project) = app.find_project(&edit.project_id) else {
        app.set_warning("Project no longer available");
        return;
    };
    let Some(idx) = edited_issue_index(project, &edit) else {
        app.set_warning("Issue no longer exists");
        return;
    };
    let issue = &project.issues[idx];
    if !SessionChange::of(issue, &edit.dialog).kills_session {
        if let Some(brief) = apply_edit(app, edit) {
            send_kind_brief(app, action_tx, brief);
        }
        return;
    }

    let key = LaunchKey::new(&edit.project_id, &issue.id);
    // An in-flight launch is still detecting its session id; killing the
    // session out from under it wastes the launch and leaves its result
    // describing a dead pane. Block the destructive edits until the
    // launch settles.
    if app.is_launching(&key) {
        app.set_warning(
            "Launch in progress; wait for it before switching agent or kind, or starting a new session",
        );
        return;
    }

    let session_name = issue.session_name(&project.config.project_name);
    let project_root = project.config.project_root.clone();
    app.session_resets.insert(key.clone());
    app.begin_busy();
    app.set_message(format!("Resetting the session of {}...", key.issue_id));
    let tx = action_tx.clone();
    thread::spawn(move || {
        let (message, message_kind, edit) =
            match agent::terminate_session(&project_root, &session_name) {
                Ok(_) => (String::new(), MessageKind::Info, Some(Box::new(edit))),
                Err(e) => (
                    format!("Failed to reset session: {e}"),
                    MessageKind::Error,
                    None,
                ),
            };
        let _ = tx.send(ActionResult {
            message,
            message_kind,
            session_reset: Some(SessionReset {
                key,
                session_name,
                edit,
            }),
            ..Default::default()
        });
    });
}

/// Apply the edit a session kill was waiting for. The session is gone, so a
/// kind change in the same edit has no live agent to tell: its brief goes
/// out with the next launch.
pub fn finish_session_reset(app: &mut App, reset: SessionReset) {
    app.session_resets.remove(&reset.key);
    let Some(edit) = reset.edit else {
        return;
    };
    // Drop the cached liveness so a relaunch works before the next tmux poll.
    if let Some(project) = app.find_project_mut(&reset.key.project_id) {
        project.live.active_sessions.remove(&reset.session_name);
    }
    let _ = apply_edit(app, *edit);
}

/// Tell the issue's live session about its new kind, off the UI thread.
/// Without a live session the issue keeps `kind_brief_pending` and the next
/// launch resumes with the brief.
fn send_kind_brief(app: &mut App, action_tx: &mpsc::Sender<ActionResult>, brief: KindBrief) {
    app.begin_busy();
    let tx = action_tx.clone();
    thread::spawn(move || {
        let KindBrief {
            key,
            issue,
            config,
            unlinked_worktree,
        } = brief;
        let unlinked = unlinked_worktree
            .map(|wt| format!("; worktree {wt} unlinked, remove it manually"))
            .unwrap_or_default();
        let result = match agent::deliver_kind_brief(&issue, &config) {
            Ok(true) => ActionResult {
                message: format!(
                    "Updated {} (agent kept and told about its new role{unlinked})",
                    issue.id
                ),
                kind_brief_delivered: Some(key),
                ..Default::default()
            },
            Ok(false) => ActionResult {
                message: format!(
                    "Updated {} (agent is told about its new role on the next launch{unlinked})",
                    issue.id
                ),
                ..Default::default()
            },
            Err(e) => ActionResult {
                message: format!(
                    "Could not tell the agent of {} about its new role: {e}",
                    issue.id
                ),
                message_kind: MessageKind::Warning,
                ..Default::default()
            },
        };
        let _ = tx.send(result);
    });
}

/// The live session heard about the kind change, so no brief is owed.
pub fn finish_kind_brief(app: &mut App, key: &LaunchKey) {
    let Some(project) = app.find_project_mut(&key.project_id) else {
        return;
    };
    let Ok(issue) = crate::ops::find_issue_mut(&mut project.issues, &key.issue_id) else {
        return;
    };
    if issue.kind_brief_pending {
        issue.kind_brief_pending = false;
        project.mark_dirty();
    }
}

/// Apply a saved edit. Returns the brief to send when the edit changed the
/// kind across the orchestrator boundary.
fn apply_edit(app: &mut App, edit: IssueEdit) -> Option<KindBrief> {
    let IssueEdit {
        project_id,
        dialog,
        title,
        prompt,
    } = &edit;
    let Some(project) = app.find_project_mut(project_id) else {
        app.set_warning("Project no longer available");
        return None;
    };
    let Some(idx) = edited_issue_index(project, &edit) else {
        app.set_warning("Issue no longer exists");
        return None;
    };
    // A worktree the git poller hasn't reported on (a Done card's) counts as
    // in use, so it stays linked.
    let worktree_clean = project
        .worktree_status_for(&project.issues[idx])
        .is_some_and(|status| status.is_clean());
    let issue = &mut project.issues[idx];
    let worktree_before = issue.worktree.clone();
    let change = SessionChange::of(issue, dialog);

    issue.title = title.clone();
    issue.prompt = prompt.clone();
    if picker_moved(dialog) {
        let _ = issue.set_agent_kind(dialog.agent_kind);
    }
    issue.agent_mode = dialog.agent_mode;
    let _ = issue.set_kind(dialog.kind, worktree_clean);

    apply_linear_fields(issue, dialog);
    apply_linear_project_fields(issue, dialog);
    apply_pr_fields(issue, dialog);
    for agent in &change.forgotten {
        issue.forget_session(*agent);
    }

    let updated_id = issue.id.clone();
    let unlinked_worktree = worktree_before.filter(|_| issue.worktree.is_none());
    let brief = change.crossed_orchestrator_boundary.then(|| KindBrief {
        key: LaunchKey::new(project_id, &issue.id),
        issue: issue.clone(),
        config: project.config.clone(),
        unlinked_worktree: unlinked_worktree.clone(),
    });
    project.mark_dirty();

    if let Some(wt) = unlinked_worktree {
        app.set_message(format!(
            "Updated {} (worktree {} unlinked, remove it manually)",
            updated_id, wt
        ));
    } else if change.agent_changed && change.forgotten.contains(&dialog.agent_kind) {
        app.set_message(format!(
            "Updated {} (switched to {}, starts a new session)",
            updated_id, dialog.agent_kind
        ));
    } else if change.agent_changed {
        app.set_message(format!(
            "Updated {} (switched to {}, other sessions kept)",
            updated_id, dialog.agent_kind
        ));
    } else if !change.forgotten.is_empty() {
        app.set_message(format!(
            "Updated {} (next launch starts a new session)",
            updated_id
        ));
    } else {
        app.set_message(format!("Updated {}", updated_id));
    }
    brief
}

/// Open the edit dialog for `issue` right away, and look up which of its
/// stored sessions are gone in the background: that searches the agents'
/// session files, which can be many.
fn open_edit_dialog(
    app: &mut App,
    action_tx: &mpsc::Sender<ActionResult>,
    issue: &Issue,
    index: usize,
    ctx: &ActionContext,
) {
    // The pending edit is applied whole when the kill ends, so a second edit
    // saved meanwhile would be overwritten.
    if app
        .session_resets
        .contains(&LaunchKey::new(&ctx.project_id, &issue.id))
    {
        app.set_message(SESSION_RESETTING);
        return;
    }
    app.open_edit_dialog(issue, index, ctx);
    if issue.sessions.is_empty() {
        return;
    }
    let project_root = app.context_project(ctx).config.project_root.clone();
    let project_id = ctx.project_id.clone();
    let issue_id = issue.id.clone();
    let sessions = issue.sessions.clone();
    app.begin_busy();
    let tx = action_tx.clone();
    thread::spawn(move || {
        let lost = sessions
            .into_iter()
            .filter(|(kind, id)| !agent::provider(*kind).has_session(&project_root, id))
            .collect();
        let _ = tx.send(ActionResult {
            lost_sessions: Some(LostSessions {
                project_id,
                issue_id,
                sessions: lost,
            }),
            ..Default::default()
        });
    });
}

pub fn apply_lost_sessions(app: &mut App, lost: LostSessions) {
    if app.active_project_id() != lost.project_id {
        return;
    }
    let Some(dialog) = app.dialog_mut() else {
        return;
    };
    if dialog.editing_issue_id.as_deref() == Some(lost.issue_id.as_str()) {
        dialog.lost_sessions = lost.sessions;
    }
}

/// Merge a board another command saved since the last poll, so the id the
/// new card gets is free on disk too. A card whose id still clashes at the
/// save is renumbered, but by then a queued key may have launched or moved
/// it under the old id.
fn read_board_before_creating(app: &mut App, ctx: &ActionContext) {
    app.context_project_mut(ctx)
        .merge_external_state_if_changed();
}

fn submit_dialog(app: &mut App, ctx: &ActionContext, action_tx: &mpsc::Sender<ActionResult>) {
    let Some(dialog) = app.take_dialog() else {
        return;
    };
    let dialog = *dialog;

    let title = dialog.title_text().trim().to_string();
    if title.is_empty() {
        app.set_warning("Title cannot be empty");
        return;
    }

    let prompt_text = dialog.prompt_text();
    let prompt = if prompt_text.trim().is_empty() {
        None
    } else {
        Some(prompt_text)
    };

    let proj_id = ctx.project_id.clone();

    if dialog.is_editing() {
        let edit = IssueEdit {
            project_id: proj_id,
            dialog,
            title,
            prompt,
        };
        submit_edit(app, action_tx, edit);
        return;
    }

    read_board_before_creating(app, ctx);
    let Some(p) = app.find_project(&proj_id) else {
        app.set_warning("Project no longer available");
        return;
    };
    let id = p.next_issue_id();
    let column = dialog.target_column.unwrap_or(Column::Todo);
    // Share the CLI's create invariant so a Done-column creation stamps
    // `done_at` here too, instead of relying on the `Project::new` backfill.
    let mut issue = Issue::build(
        IssueDraft {
            id: id.clone(),
            title,
            column,
            agent_kind: dialog.agent_kind,
            kind: dialog.kind,
            agent_mode: dialog.agent_mode,
            prompt,
            model: None,
        },
        crate::clock::unix_now(),
    );

    apply_linear_fields(&mut issue, &dialog);
    apply_linear_project_fields(&mut issue, &dialog);
    apply_pr_fields(&mut issue, &dialog);

    let Some(p) = app.find_project_mut(&proj_id) else {
        app.set_warning("Project no longer available");
        return;
    };
    p.add_issue(issue);

    app.set_message(format!("Created {}", id));
}

fn apply_linear_fields(issue: &mut Issue, dialog: &crate::app::DialogState) {
    if dialog.linear_detached {
        issue.linear_links.clear();
    } else if !dialog.linear_issues.is_empty() {
        issue.linear_links = dialog
            .linear_issues
            .iter()
            .map(|li| LinkedLinear {
                id: li.id.clone(),
                identifier: li.identifier.clone(),
                url: li.url.clone(),
                imported: false,
            })
            .collect();
    }
}

fn apply_linear_project_fields(issue: &mut Issue, dialog: &crate::app::DialogState) {
    // Untouched, the dialog's copy may be stale (a CLI attach while it was
    // open). `set_kind` already dropped projects if the issue left the
    // orchestrator kind.
    if dialog.kind.links_linear_projects() && dialog.linear_projects_edited {
        issue.linear_projects = dialog.linear_projects.clone();
    }
}

fn apply_pr_fields(issue: &mut Issue, dialog: &crate::app::DialogState) {
    issue.github_stack = dialog.github_stack;
    if issue
        .stack_review_import
        .as_ref()
        .is_some_and(|import| issue.github_stack != Some(import.stack_number))
    {
        issue.stack_review_import = None;
    }
    if dialog.github_pr_cleared {
        issue.github_pr_links.clear();
    } else if !dialog.github_prs.is_empty() {
        issue.github_pr_links = dialog.github_prs.clone();
    }
}

fn handle_linear_picker(
    app: &mut App,
    action: Action,
    ctx: &ActionContext,
    linear_wake_tx: &mpsc::Sender<()>,
    pr_wake_tx: &mpsc::Sender<crate::github_poll::Wake>,
) {
    match action {
        Action::LinearPickerClose => {
            app.close_overlay();
        }
        Action::PickerSwitchTab => {
            let tabs = app.picker_tabs();
            if tabs.len() > 1 {
                let current = tabs.iter().position(|t| *t == app.picker_tab).unwrap_or(0);
                app.picker_tab = tabs[(current + 1) % tabs.len()];
                if let Some(picker) = app.import_picker_mut() {
                    picker.selected = 0;
                }
            }
        }
        Action::LinearPickerDown => {
            let count = match app.picker_tab {
                ImportSource::Linear => app.filtered_linear_issues().len(),
                ImportSource::LinearProject => app.filtered_linear_projects().len(),
                ImportSource::GitHub => app.filtered_github_prs().len(),
            };
            if let Some(picker) = app.import_picker_mut() {
                if count > 0 && picker.selected < count - 1 {
                    picker.selected += 1;
                }
            }
        }
        Action::LinearPickerUp => {
            if let Some(picker) = app.import_picker_mut() {
                if picker.selected > 0 {
                    picker.selected -= 1;
                }
            }
        }
        Action::LinearPickerChar(c) => {
            if let Some(picker) = app.import_picker_mut() {
                picker.search.push(c);
                picker.selected = 0;
            }
        }
        Action::LinearPickerBackspace => {
            if let Some(picker) = app.import_picker_mut() {
                picker.search.pop();
                picker.selected = 0;
            }
        }
        Action::AttachStack => attach_selected_stack(app, ctx),
        Action::LinearPickerSelect => match (app.is_attaching(), app.picker_tab) {
            (true, ImportSource::Linear) => attach_linear_to_dialog(app),
            (true, ImportSource::LinearProject) => attach_linear_project_to_dialog(app),
            (true, ImportSource::GitHub) => attach_github_to_dialog(app),
            (false, ImportSource::Linear) => import_linear_issue(app, ctx),
            (false, ImportSource::LinearProject) => import_linear_project(app, ctx),
            (false, ImportSource::GitHub) => import_github_pr(app, ctx),
        },
        Action::LinearPickerRefresh => match app.picker_tab {
            ImportSource::Linear | ImportSource::LinearProject => {
                let _ = linear_wake_tx.send(());
                app.set_message("Refreshing Linear...");
            }
            ImportSource::GitHub => {
                let _ = pr_wake_tx.send(crate::github_poll::Wake::Refresh);
                app.set_message("Refreshing GitHub PRs...");
            }
        },
        _ => {}
    }
}

fn handle_link_picker(app: &mut App, action: Action, ctx: &ActionContext) {
    match action {
        Action::LinkPickerClose => app.close_overlay(),
        Action::LinkPickerDown => app.link_picker_move_down(),
        Action::LinkPickerUp => app.link_picker_move_up(),
        Action::LinkPickerChar(c) => app.link_picker_push_char(c),
        Action::LinkPickerBackspace => app.link_picker_delete_char(),
        Action::LinkPickerSelect => toggle_selected_link(app, ctx),
        _ => {}
    }
}

/// Toggle a symmetric link between the picker anchor and the highlighted
/// candidate, mutating both issues in memory. The dirty flag flushes to disk.
fn toggle_selected_link(app: &mut App, ctx: &ActionContext) {
    let Some(picker) = app.link_picker() else {
        return;
    };
    let candidates = app.link_picker_candidates();
    let Some((candidate_id, _, _)) = candidates.get(picker.selected) else {
        return;
    };
    let anchor_id = picker.anchor_id.clone();
    let candidate_id = candidate_id.clone();

    let project = app.context_project_mut(ctx);
    let Ok(anchor) = crate::ops::find_issue(&project.issues, &anchor_id) else {
        return;
    };
    let link = !anchor.is_linked_to(&candidate_id);
    if crate::ops::set_linked(&mut project.issues, &anchor_id, &candidate_id, link).is_ok() {
        project.drop_marks_hidden_by_roll_up();
        project.mark_dirty();
    }
}

fn attach_linear_to_dialog(app: &mut App) {
    let filtered = app.filtered_linear_issues();
    let selected_idx = app.import_picker().map(|p| p.selected).unwrap_or(0);

    let linear_issue = match filtered.get(selected_idx) {
        Some(i) => (*i).clone(),
        None => return,
    };

    if let Some(dialog) = app.dialog_mut() {
        if let Some(pos) = dialog
            .linear_issues
            .iter()
            .position(|l| l.id == linear_issue.id)
        {
            dialog.linear_issues.remove(pos);
        } else {
            dialog.linear_issues.push(linear_issue);
            dialog.linear_detached = false;
        }
    }
}

fn import_linear_issue(app: &mut App, ctx: &ActionContext) {
    let filtered = app.filtered_linear_issues();
    let selected_idx = app.import_picker().map(|p| p.selected).unwrap_or(0);

    let linear_issue = match filtered.get(selected_idx) {
        Some(i) => (*i).clone(),
        None => return,
    };

    let id = linear_issue.identifier.to_lowercase();

    let proj_id = ctx.project_id.clone();
    let Some(project) = app.find_project(&proj_id) else {
        app.set_warning("Project no longer available");
        app.close_overlay();
        return;
    };

    if project.issues.iter().any(|i| i.id == id) {
        app.set_message(format!(
            "{} is already on the board",
            linear_issue.identifier
        ));
        app.close_overlay();
        return;
    }

    let issue = Issue {
        linear_links: vec![LinkedLinear {
            id: linear_issue.id.clone(),
            identifier: linear_issue.identifier.clone(),
            url: linear_issue.url.clone(),
            imported: true,
        }],
        linear_title: Some(linear_issue.title.clone()),
        ..project.new_issue(id, linear_issue.title.clone(), Column::Todo)
    };

    push_imported_todo(
        app,
        &proj_id,
        issue,
        format!("Imported {}", linear_issue.identifier),
    );
}

/// Add an imported issue to Todo, select it, and close the picker.
fn push_imported_todo(app: &mut App, proj_id: &ProjectId, issue: Issue, message: String) {
    let Some(p) = app.find_project_mut(proj_id) else {
        return;
    };
    p.add_issue(issue);

    app.set_message(message);
    app.close_overlay();
}

fn attach_linear_project_to_dialog(app: &mut App) {
    let Some(project) = selected_linear_project(app) else {
        return;
    };

    if let Some(dialog) = app.dialog_mut() {
        if let Some(pos) = dialog
            .linear_projects
            .iter()
            .position(|p| p.id == project.id)
        {
            dialog.linear_projects.remove(pos);
        } else {
            dialog.linear_projects.push(project.to_link(false));
        }
        dialog.linear_projects_edited = true;
    }
}

/// Import a Linear project as a new orchestrator issue in Todo.
fn import_linear_project(app: &mut App, ctx: &ActionContext) {
    let Some(linear_project) = selected_linear_project(app) else {
        return;
    };
    read_board_before_creating(app, ctx);

    let proj_id = ctx.project_id.clone();
    let Some(project) = app.find_project(&proj_id) else {
        app.set_warning("Project no longer available");
        app.close_overlay();
        return;
    };

    if project
        .issues
        .iter()
        .any(|i| i.linear_projects.iter().any(|p| p.id == linear_project.id))
    {
        app.set_message(format!("{} is already on the board", linear_project.name));
        app.close_overlay();
        return;
    }

    let issue = Issue {
        kind: IssueKind::Orchestrator,
        linear_projects: vec![linear_project.to_link(true)],
        linear_title: Some(linear_project.name.clone()),
        ..project.new_issue(
            project.next_issue_id(),
            linear_project.name.clone(),
            Column::Todo,
        )
    };

    push_imported_todo(
        app,
        &proj_id,
        issue,
        format!("Imported {} as an orchestrator", linear_project.name),
    );
}

fn selected_linear_project(app: &App) -> Option<LinearProject> {
    let selected_idx = app.import_picker().map(|p| p.selected).unwrap_or(0);
    app.filtered_linear_projects()
        .get(selected_idx)
        .map(|p| (*p).clone())
}

fn import_github_pr(app: &mut App, ctx: &ActionContext) {
    let filtered = app.filtered_github_prs();
    let selected_idx = app.import_picker().map(|p| p.selected).unwrap_or(0);

    let pr = match filtered.get(selected_idx) {
        Some(entry) => match entry.status {
            Some(pr) => pr.clone(),
            None => {
                app.set_warning("PR status unavailable; Ctrl+r to refresh");
                return;
            }
        },
        None => return,
    };
    read_board_before_creating(app, ctx);

    let proj_id = ctx.project_id.clone();
    let Some(project) = app.find_project(&proj_id) else {
        app.set_warning("Project no longer available");
        app.close_overlay();
        return;
    };

    if project.issues.iter().any(|i| i.has_pr_number(pr.number)) {
        app.set_warning(format!("PR #{} is already on the board", pr.number));
        app.close_overlay();
        return;
    }

    let issue = Issue {
        github_pr_links: vec![LinkedGithubPr {
            number: pr.number,
            imported: true,
            import_source: Some(PrImportSource::Authored),
        }],
        ..project.new_issue(
            project.next_issue_id(),
            pr.title.clone(),
            Column::CodeReview,
        )
    };

    let Some(p) = app.find_project_mut(&proj_id) else {
        return;
    };
    p.add_issue(issue);

    app.set_message(format!("Imported PR #{}", pr.number));
    app.close_overlay();
}

fn handle_stack_details(app: &mut App, action: Action, ch: &ActionChannels<'_>) -> PostAction {
    let Some(details) = app.stack_details() else {
        return PostAction::None;
    };
    let ctx = ActionContext {
        project_id: details.project_id.clone(),
    };
    let selected = details.selected;
    let issue = app
        .find_project(&ctx.project_id)
        .and_then(|project| {
            project
                .issues
                .iter()
                .find(|issue| issue.id == details.issue_id)
        })
        .cloned();
    if action == Action::CloseStack || issue.as_ref().is_none_or(|issue| !issue.has_pr()) {
        app.close_overlay();
        return PostAction::None;
    }
    let Some(issue) = issue else {
        return PostAction::None;
    };
    match action {
        Action::StackDown | Action::StackUp => {
            let count = app.context_project(&ctx).detail_members(&issue).len();
            if let Some(details) = app.stack_details_mut() {
                if action == Action::StackDown {
                    details.selected = (details.selected + 1).min(count.saturating_sub(1));
                } else {
                    details.selected = details.selected.saturating_sub(1);
                }
            }
        }
        Action::SyncPRs => {
            let _ = ch.pr_wake_tx.send(crate::github_poll::Wake::Refresh);
        }
        Action::OpenPR => {
            let project = app.context_project(&ctx);
            let Some(number) = project
                .detail_members(&issue)
                .get(selected)
                .map(|member| member.number)
            else {
                app.set_warning("No PR selected");
                return PostAction::None;
            };
            let cwd = project.config.project_root.join("main");
            spawn_open_prs(app, ch, cwd, vec![number], String::new());
        }
        Action::OpenAllPRs | Action::OpenReviewPR => {
            return open_pr_group(app, action, &ctx, &issue, ch)
        }
        _ => {}
    }
    PostAction::None
}

fn open_pr_group(
    app: &mut App,
    action: Action,
    ctx: &ActionContext,
    issue: &Issue,
    ch: &ActionChannels<'_>,
) -> PostAction {
    let project = app.context_project(ctx);
    let is_stack = issue.github_stack.is_some();
    let numbers = match project.detail_open_numbers(issue) {
        Ok(numbers) => numbers,
        Err(message) => {
            app.set_warning(message);
            return PostAction::None;
        }
    };
    let cwd = project.config.project_root.join("main");
    if action != Action::OpenReviewPR {
        spawn_open_prs(app, ch, cwd, numbers, String::new());
        return PostAction::None;
    }
    if !app.tools.tuicr {
        app.set_warning("tuicr is not installed");
        return PostAction::None;
    }
    let session = issue.session_name(&project.config.project_name);
    let alive = project.is_session_alive(&session);
    let popup_title = issue.popup_title();
    let tx = ch.action_tx.clone();
    app.begin_busy();
    app.set_message(if is_stack {
        "Opening stack review..."
    } else {
        "Opening PR review..."
    });
    thread::spawn(move || {
        let result = match tuicr::open_stack(&session, &cwd, &numbers, alive) {
            Ok(()) => ActionResult {
                message: if is_stack {
                    format!("Reviewing {} PRs in stack order", numbers.len())
                } else {
                    format!("Reviewing {} PRs", numbers.len())
                },
                session_to_open: Some(session),
                popup_title: Some(popup_title),
                ..Default::default()
            },
            Err(error) => ActionResult {
                message: format!("Failed to open review: {error}"),
                message_kind: MessageKind::Error,
                ..Default::default()
            },
        };
        let _ = tx.send(result);
    });
    PostAction::None
}

fn attach_selected_stack(app: &mut App, ctx: &ActionContext) {
    if app.picker_tab != ImportSource::GitHub {
        return;
    }
    let selected = app.import_picker().map(|p| p.selected).unwrap_or(0);
    let prs = app.filtered_github_prs();
    let Some(pr) = prs.get(selected) else { return };
    let project = app.context_project(ctx);
    if project.live.gh_missing || project.live.stacks_unsupported {
        return;
    }
    if !project.live.stacks_available {
        let message = format!(
            "Stack data {}; Ctrl+r to refresh",
            project.live.missing_github_status()
        );
        app.set_warning(&message);
        return;
    }
    let Some(stack) = project.stack_for_pr(pr.number) else {
        app.set_warning("This PR does not belong to a known stack");
        return;
    };
    let number = stack.number;
    let selected_number = pr.number;
    if app.is_attaching() {
        if let Some(dialog) = app.dialog_mut() {
            if dialog.github_stack == Some(number) {
                dialog.github_stack = None;
            } else {
                dialog.github_stack = Some(number);
            }
        }
        app.focus_github_picker_pr(selected_number);
        return;
    }
    let title = pr.title().to_string();
    read_board_before_creating(app, ctx);
    let project = app.context_project(ctx);
    if project
        .issues
        .iter()
        .any(|issue| issue.github_stack == Some(number))
    {
        app.set_warning(format!("Stack #{number} is already on the board"));
        return;
    }
    let issue = Issue {
        github_stack: Some(number),
        ..project.new_issue(project.next_issue_id(), title, Column::CodeReview)
    };
    let project = app.context_project_mut(ctx);
    project.add_issue(issue);
    app.close_overlay();
    app.set_message(format!("Imported stack #{number}"));
}

fn attach_github_to_dialog(app: &mut App) {
    let filtered = app.filtered_github_prs();
    let selected_idx = app.import_picker().map(|p| p.selected).unwrap_or(0);

    let number = match filtered.get(selected_idx) {
        Some(pr) => pr.number,
        None => return,
    };

    if let Some(dialog) = app.dialog_mut() {
        if let Some(pos) = dialog.github_prs.iter().position(|p| p.number == number) {
            dialog.github_prs.remove(pos);
        } else {
            dialog.github_prs.push(LinkedGithubPr {
                number,
                imported: false,
                import_source: None,
            });
            dialog.github_pr_cleared = false;
        }
    }
    app.focus_github_picker_pr(number);
}

fn handle_prune_dialog(app: &mut App, action: Action, action_tx: &mpsc::Sender<ActionResult>) {
    match action {
        Action::PruneCancel => app.close_overlay(),
        Action::PruneConfirm => submit_prune_dialog(app, action_tx),
        _ => {
            let Some(dialog) = app.prune_dialog_mut() else {
                return;
            };
            match action {
                Action::PruneMoveUp => dialog.move_up(),
                Action::PruneMoveDown => dialog.move_down(),
                Action::PruneToggle => dialog.toggle_current(),
                Action::PruneSelectAllRemove => dialog.select_all_remove(),
                Action::PruneSelectAllKeep => dialog.select_all_keep(),
                _ => {}
            }
        }
    }
}

fn submit_prune_dialog(app: &mut App, action_tx: &mpsc::Sender<ActionResult>) {
    let Some(dialog) = app.prune_dialog_mut() else {
        return;
    };

    let (to_remove, dirty) = crate::prune::partition_selection(&dialog.candidates);
    if to_remove.is_empty() && !dirty.is_empty() {
        dialog.error = Some(format!(
            "Refusing: dirty worktrees can't be pruned ({}). Commit/stash first.",
            dirty.join(", ")
        ));
        return;
    }

    if to_remove.is_empty() {
        app.set_message("Nothing to prune");
        app.close_overlay();
        return;
    }

    let project_id = dialog.project_id.clone();
    app.close_overlay();
    spawn_prune(app, action_tx, project_id, to_remove, dirty, false);
}

/// The git poll skips Done issues' worktrees, the usual prune candidates,
/// so ask git about the ones the open dialog has no status for.
fn load_prune_statuses(app: &mut App, action_tx: &mpsc::Sender<ActionResult>) {
    let Some(dialog) = app.prune_dialog() else {
        return;
    };
    let names = dialog.unknown_status_names();
    let project_id = dialog.project_id.clone();
    let Some(project) = app.find_project(&project_id) else {
        return;
    };
    if names.is_empty() {
        return;
    }
    let project_root = project.config.project_root.clone();
    if let Some(dialog) = app.prune_dialog_mut() {
        dialog.loading = true;
    }
    app.begin_busy();

    let tx = action_tx.clone();
    thread::spawn(move || {
        let statuses = crate::prune::worktree_statuses(&project_root, &names);
        let _ = tx.send(ActionResult {
            prune_statuses: Some((project_id, statuses)),
            ..Default::default()
        });
    });
}

/// Run a prune off the main thread and send its outcome back.
fn spawn_prune(
    app: &mut App,
    action_tx: &mpsc::Sender<ActionResult>,
    project_id: ProjectId,
    to_remove: Vec<crate::prune::PruneTarget>,
    dirty: Vec<String>,
    force_plans: bool,
) {
    let Some(project) = app.find_project(&project_id) else {
        app.set_warning("Project no longer available");
        return;
    };
    let project_root = project.config.project_root.clone();

    app.begin_busy();
    app.set_message(format!(
        "Pruning {}...",
        count_of(to_remove.len(), "worktree")
    ));

    let tx = action_tx.clone();
    thread::spawn(move || {
        let outcome =
            crate::prune::execute_removals(&project_root, &to_remove, &dirty, force_plans);
        let (message, message_kind) = format_prune_result(&outcome);
        let _ = tx.send(ActionResult {
            message,
            message_kind,
            prune_outcome: Some((project_id, outcome)),
            ..Default::default()
        });
        crate::worktree::empty_trash(&project_root);
    });
}

/// Hold worktrees a prune kept because their plan couldn't be saved until
/// `show_queued_force_prune` can offer removing them anyway.
pub fn queue_force_prune(
    app: &mut App,
    project_id: ProjectId,
    targets: Vec<crate::prune::PruneTarget>,
) {
    if targets.is_empty() {
        return;
    }
    app.queued_force_prunes
        .retain(|(queued_project, _)| *queued_project != project_id);
    app.queued_force_prunes.push((project_id, targets));
}

/// Ask whether to remove one project's queued worktrees anyway. Waits for
/// Normal mode like `show_queued_force_archive`. Returns whether a prompt
/// opened.
pub fn show_queued_force_prune(app: &mut App) -> bool {
    if !matches!(app.overlay(), Overlay::None) || app.queued_force_prunes.is_empty() {
        return false;
    }
    let (project_id, targets) = app.queued_force_prunes.remove(0);
    let message = match targets.as_slice() {
        [target] => format!(
            "Kept {}: its plan couldn't be saved. Remove it anyway and lose the plan? (y/n)",
            target.worktree
        ),
        _ => {
            let mut named: Vec<String> = targets
                .iter()
                .take(FORCE_PROMPT_NAMED)
                .map(|target| target.worktree.clone())
                .collect();
            if targets.len() > FORCE_PROMPT_NAMED {
                named.push(format!("{} more", targets.len() - FORCE_PROMPT_NAMED));
            }
            format!(
                "Kept {} worktrees whose plan couldn't be saved ({}). Remove them anyway and lose the plans? (y/n)",
                targets.len(),
                named.join(", ")
            )
        }
    };
    app.start_confirm(
        message,
        ConfirmAction::ForcePrune {
            project_id,
            targets,
        },
    );
    true
}

fn format_prune_result(outcome: &crate::prune::PruneOutcome) -> (String, MessageKind) {
    let removed = count_of(outcome.removed_count(), "worktree");
    let failed = outcome.failed_count();
    if failed == 0 {
        return (format!("Pruned {removed}"), MessageKind::Info);
    }
    let failure_summary: Vec<String> = outcome
        .results
        .iter()
        .filter_map(|r| match &r.outcome {
            crate::prune::RemoveOutcome::Failed(msg) => Some(format!("{}: {}", r.worktree, msg)),
            crate::prune::RemoveOutcome::PlanNotSaved { error, .. } => {
                Some(format!("{}: plan not saved, {}", r.worktree, error))
            }
            crate::prune::RemoveOutcome::Removed => None,
        })
        .collect();
    (
        format!(
            "Pruned {removed}, {failed} failed ({}), see .bork/errors.log",
            failure_summary.join("; ")
        ),
        MessageKind::Warning,
    )
}

fn handle_sidebar(app: &mut App, action: Action) -> PostAction {
    match action {
        Action::ToggleSidebar => {
            app.close_overlay();
            PostAction::None
        }
        Action::SidebarSelect => {
            if let Some(ref mut sidebar) = app.sidebar {
                let proj_id = app.projects[sidebar.selected].id();
                sidebar.swimlanes = vec![proj_id.clone()];
                app.close_overlays();
                app.focused_swimlane = 0;

                if proj_id != app.focused_project {
                    return PostAction::SwitchProject { id: proj_id };
                }
            }
            PostAction::None
        }
        Action::SidebarDown => {
            if let Some(ref mut sidebar) = app.sidebar {
                if !app.projects.is_empty() {
                    sidebar.selected = (sidebar.selected + 1) % app.projects.len();
                }
            }
            PostAction::None
        }
        Action::SidebarUp => {
            if let Some(ref mut sidebar) = app.sidebar {
                if !app.projects.is_empty() {
                    if sidebar.selected == 0 {
                        sidebar.selected = app.projects.len() - 1;
                    } else {
                        sidebar.selected -= 1;
                    }
                }
            }
            PostAction::None
        }
        Action::SidebarToggleSwimlane => {
            let lane_count = app.visible_swimlane_count();
            if let Some(ref mut sidebar) = app.sidebar {
                let idx = sidebar.selected;
                let proj_id = app.projects[idx].id();
                if let Some(pos) = sidebar.swimlanes.iter().position(|id| *id == proj_id) {
                    if sidebar.swimlanes.len() > 1 {
                        sidebar.swimlanes.remove(pos);
                        if proj_id == app.focused_project {
                            app.focused_project = sidebar.swimlanes[0].clone();
                        }
                        if app.focused_swimlane == pos {
                            app.focused_swimlane = pos.min(sidebar.swimlanes.len() - 1);
                        } else if app.focused_swimlane > pos {
                            app.focused_swimlane -= 1;
                        }
                    }
                } else if lane_count < 3 {
                    sidebar.swimlanes.push(proj_id);
                } else {
                    app.set_warning("Maximum 3 projects visible");
                }
            }
            PostAction::None
        }
        Action::SidebarMoveUp | Action::SidebarMoveDown => {
            let up = action == Action::SidebarMoveUp;
            if let Some(order) = app.move_sidebar_project(up) {
                if let Err(e) = crate::global_config::set_project_order(&order) {
                    app.set_error(format!("Failed to save project order: {e}"));
                }
            }
            PostAction::None
        }
        Action::SidebarRename => {
            if let Some(project_id) = app.sidebar_selected_id() {
                let buffer = app.project_display_name(&project_id);
                app.open_sidebar_rename(ProjectRename { project_id, buffer });
            }
            PostAction::None
        }
        Action::SidebarRemove => {
            let Some(project_id) = app.sidebar_selected_id() else {
                return PostAction::None;
            };
            if project_id == app.focused_project {
                app.set_warning("Can't remove the open project, switch to another one first");
                return PostAction::None;
            }
            let name = app.project_display_name(&project_id);
            if app.board_unsaved(&project_id) {
                app.set_warning(format!("Can't remove '{name}' until its board is saved"));
                return PostAction::None;
            }
            app.start_confirm(
                format!("Remove '{name}' from the project list? Files stay on disk (y/n)"),
                ConfirmAction::RemoveProject { project_id },
            );
            PostAction::None
        }
        Action::ShowHelp => {
            app.open_help();
            PostAction::None
        }
        _ => PostAction::None,
    }
}

fn handle_sidebar_rename(app: &mut App, action: Action) {
    let Some(rename) = app.sidebar_rename_mut() else {
        return;
    };
    match action {
        Action::SearchChar(c) => rename.buffer.push(c),
        Action::SearchBackspace => {
            rename.buffer.pop();
        }
        Action::SearchCancel => app.close_overlay(),
        Action::SearchConfirm => {
            let name = rename.buffer.trim().to_string();
            let project_id = rename.project_id.clone();
            if name.is_empty() {
                app.set_warning("Project name can't be empty");
                return;
            }
            let Some(project) = app.find_project(&project_id) else {
                app.close_overlay();
                return;
            };
            // Renaming back to the config name clears the label, so later
            // config.toml edits show up again.
            let label = Some(name.as_str()).filter(|name| *name != project.config.project_name);
            // Errors keep the field open so the name can be fixed.
            match crate::global_config::set_project_label(&project_id, label) {
                Ok(entries) => {
                    app.sync_with_registry(&entries);
                    app.close_overlay();
                }
                Err(e) => app.set_error(format!("Rename failed: {e}")),
            }
        }
        _ => {}
    }
}

fn unregister_sidebar_project(app: &mut App, project_id: ProjectId) {
    let name = app.project_display_name(&project_id);
    match crate::global_config::unregister_project(&project_id) {
        Ok(_) => {
            app.remove_projects(&[project_id]);
            app.show_message(
                format!("Removed '{name}' from the project list"),
                MessageKind::Info,
            );
        }
        Err(e) => app.set_error(format!("Failed to remove '{name}': {e}")),
    }
}

fn handle_confirm(app: &mut App, action: Action, action_tx: &mpsc::Sender<ActionResult>) {
    let action = match action {
        Action::ConfirmDefault => {
            let confirms = app
                .pending_confirm()
                .is_some_and(ConfirmAction::enter_confirms);
            if confirms {
                Action::ConfirmYes
            } else {
                Action::ConfirmNo
            }
        }
        other => other,
    };
    match action {
        Action::ConfirmYes => {
            if let Some(confirm_action) = app.take_confirm_action() {
                match confirm_action {
                    ConfirmAction::KillSession {
                        issue_ids,
                        project_id,
                    } => run_confirmed(
                        app,
                        action_tx,
                        project_id,
                        &issue_ids,
                        "Killed",
                        "session",
                        |config, _, issue| {
                            let session_name = issue.session_name(&config.project_name);
                            terminate_to_result(
                                &config.project_root,
                                &session_name,
                                format!("Session '{}' killed", session_name),
                                format!("Session '{}' was already stopped", session_name),
                            )
                        },
                    ),
                    ConfirmAction::DeleteIssue {
                        issue_ids,
                        project_id,
                    } => run_confirmed(
                        app,
                        action_tx,
                        project_id,
                        &issue_ids,
                        "Deleted",
                        "issue",
                        |config, project_id, issue| {
                            let mut result = terminate_to_result(
                                &config.project_root,
                                &issue.session_name(&config.project_name),
                                format!("Deleted {} and killed session", issue.id),
                                format!("Deleted {}", issue.id),
                            );
                            // Saved plans stay until the deleted issue is
                            // purged, so a restore gets them back.
                            if result.message_kind != MessageKind::Error {
                                result
                                    .issues_to_delete
                                    .push((project_id.clone(), issue.id.clone()));
                            }
                            result
                        },
                    ),
                    ConfirmAction::RemoveProject { project_id } => {
                        unregister_sidebar_project(app, project_id)
                    }
                    ConfirmAction::CloseWindow => app.close_window_requested = true,
                    ConfirmAction::Quit => app.should_quit = true,
                    ConfirmAction::ForcePrune {
                        project_id,
                        targets,
                    } => spawn_prune(app, action_tx, project_id, targets, Vec::new(), true),
                    ConfirmAction::ArchiveIssue {
                        issue_ids,
                        project_id,
                        attempt,
                    } => run_confirmed(
                        app,
                        action_tx,
                        project_id,
                        &issue_ids,
                        "Archived",
                        "issue",
                        move |config, project_id, issue| {
                            let removal = archive_removal(&attempt, &issue.id);
                            archive_issue_off_thread(config, project_id, issue, removal)
                        },
                    ),
                }
            }
        }
        Action::ConfirmNo => {
            app.close_overlay();
        }
        _ => {}
    }
}

/// How a confirmed archive removes `issue_id`'s worktree. A forced archive
/// follows an attempt that stopped short: the teardown already ran, unless
/// the attempt stopped at an unsaved plan (`teardown_due`).
fn archive_removal(attempt: &ArchiveAttempt, issue_id: &str) -> Removal {
    match attempt {
        ArchiveAttempt::First => Removal::Safe,
        ArchiveAttempt::Forced { teardown_due } => {
            if teardown_due.iter().any(|id| id == issue_id) {
                Removal::Force
            } else {
                Removal::ForceSkipTeardown
            }
        }
    }
}

/// Run the off-thread half of a TUI archive (`ops::archive_teardown`). A
/// safe `removal` that stops short comes back as a force offer for the main
/// loop to confirm. On success it sets `issues_to_archive` so the main thread
/// applies the move-to-Done and worktree drop against the live in-memory
/// board, instead of writing state.json directly and racing concurrent merges.
fn archive_issue_off_thread(
    config: &AppConfig,
    project_id: &ProjectId,
    issue: &Issue,
    removal: Removal,
) -> ActionResult {
    let issue_id = &issue.id;
    let teardown = match crate::ops::archive_teardown(config, issue, removal) {
        Ok(teardown) => teardown,
        Err(e) => {
            let force_archive_offers = e
                .downcast_ref::<ForceRequired>()
                .map(|reason| vec![(project_id.clone(), issue_id.clone(), reason.clone())])
                .unwrap_or_default();
            return ActionResult {
                message: format!("Failed to archive {issue_id}: {e}"),
                message_kind: MessageKind::Error,
                force_archive_offers,
                ..Default::default()
            };
        }
    };

    let mut message = match (issue.worktree.is_some(), teardown.session_killed) {
        (true, true) => format!("Archived {issue_id} (session killed, worktree removed)"),
        (true, false) => format!("Archived {issue_id} (worktree removed)"),
        (false, true) => format!("Archived {issue_id} (session killed)"),
        (false, false) => format!("Archived {issue_id}"),
    };
    let mut message_kind = MessageKind::Info;
    if let Some(code) = teardown.teardown_failed {
        message.push_str(&format!(", but its teardown script failed (exit {code})"));
        message_kind = MessageKind::Warning;
    }
    ActionResult {
        message,
        message_kind,
        issues_to_archive: vec![(project_id.clone(), issue_id.clone())],
        ..Default::default()
    }
}

/// Hold archives that stopped short until `show_queued_force_archive` can
/// offer them. A later offer for the same card replaces the earlier one.
pub fn queue_force_archive(app: &mut App, offers: Vec<(ProjectId, String, ForceRequired)>) {
    for offer in offers {
        app.queued_force_archives
            .retain(|(project_id, issue_id, _)| (project_id, issue_id) != (&offer.0, &offer.1));
        app.queued_force_archives.push(offer);
    }
}

/// Ask whether to force one project's queued archives. Waits while the user
/// is in a dialog, search or another prompt, so a `y` meant for something
/// else never forces an archive. Returns whether a prompt opened.
pub fn show_queued_force_archive(app: &mut App) -> bool {
    if !matches!(app.overlay(), Overlay::None) {
        return false;
    }
    let Some((project_id, _, _)) = app.queued_force_archives.first() else {
        return false;
    };
    let project_id = project_id.clone();

    let (offers, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut app.queued_force_archives)
        .into_iter()
        .partition(|(offer_project, _, _)| *offer_project == project_id);
    app.queued_force_archives = rest;

    let offers: Vec<(String, ForceRequired)> = offers
        .into_iter()
        .map(|(_, issue_id, reason)| (issue_id, reason))
        .collect();
    let message = force_archive_prompt(&offers);
    // An unsaved plan stops the archive before its teardown runs.
    let teardown_due = offers
        .iter()
        .filter(|(_, reason)| matches!(reason, ForceRequired::PlanNotSaved { .. }))
        .map(|(issue_id, _)| issue_id.clone())
        .collect();
    app.start_confirm(
        message,
        ConfirmAction::ArchiveIssue {
            issue_ids: offers.into_iter().map(|(issue_id, _)| issue_id).collect(),
            project_id,
            attempt: ArchiveAttempt::Forced { teardown_due },
        },
    );
    true
}

/// How many cards a combined force prompt names before summarising the rest.
const FORCE_PROMPT_NAMED: usize = 3;

fn force_archive_prompt(offers: &[(String, ForceRequired)]) -> String {
    match offers {
        [(issue_id, ForceRequired::Uncommitted(_))] => format!(
            "{issue_id}'s worktree has uncommitted changes. Archive anyway and discard them? (y/n)"
        ),
        [(issue_id, ForceRequired::TeardownFailed { code, dirty: false })] => format!(
            "{issue_id}'s teardown script failed (exit {code}). Archive anyway? (y/n)"
        ),
        [(issue_id, ForceRequired::TeardownFailed { code, dirty: true })] => format!(
            "{issue_id}'s teardown script failed (exit {code}) and its worktree has uncommitted changes. Archive anyway and discard them? (y/n)"
        ),
        [(issue_id, ForceRequired::PlanNotSaved { error, dirty: false })] => format!(
            "{issue_id}'s plan couldn't be saved ({error}). Archive anyway and lose the plan? (y/n)"
        ),
        [(issue_id, ForceRequired::PlanNotSaved { error, dirty: true })] => format!(
            "{issue_id}'s plan couldn't be saved ({error}) and its worktree has uncommitted changes. Archive anyway, losing the plan and the changes? (y/n)"
        ),
        _ => {
            let mut named: Vec<String> = offers
                .iter()
                .take(FORCE_PROMPT_NAMED)
                .map(|(issue_id, reason)| format!("{issue_id}: {}", force_reason(reason)))
                .collect();
            if offers.len() > FORCE_PROMPT_NAMED {
                named.push(format!("{} more", offers.len() - FORCE_PROMPT_NAMED));
            }
            let any_dirty = offers.iter().any(|(_, reason)| {
                matches!(
                    reason,
                    ForceRequired::Uncommitted(_)
                        | ForceRequired::TeardownFailed { dirty: true, .. }
                        | ForceRequired::PlanNotSaved { dirty: true, .. }
                )
            });
            let any_plan = offers
                .iter()
                .any(|(_, reason)| matches!(reason, ForceRequired::PlanNotSaved { .. }));
            let question = match (any_dirty, any_plan) {
                (true, true) => "Archive anyway, losing unsaved plans and uncommitted changes?",
                (true, false) => "Archive anyway and discard their uncommitted changes?",
                (false, true) => "Archive anyway and lose the unsaved plans?",
                (false, false) => "Archive anyway?",
            };
            format!(
                "{} stopped short ({}). {question} (y/n)",
                count_of(offers.len(), "issue"),
                named.join(", ")
            )
        }
    }
}

fn force_reason(reason: &ForceRequired) -> String {
    match reason {
        ForceRequired::Uncommitted(_) => "uncommitted changes".to_string(),
        ForceRequired::TeardownFailed { code, dirty: false } => format!("teardown exit {code}"),
        ForceRequired::TeardownFailed { code, dirty: true } => {
            format!("teardown exit {code}, uncommitted changes")
        }
        ForceRequired::PlanNotSaved { dirty: false, .. } => "plan not saved".to_string(),
        ForceRequired::PlanNotSaved { dirty: true, .. } => {
            "plan not saved, uncommitted changes".to_string()
        }
    }
}

/// Apply a completed archive to the in-memory board: drop the worktree and
/// move the issue to Done (stamping `done_at`). Mirrors `delete_issue_from_app`
/// so state mutation happens on the main thread after the async teardown.
pub fn archive_issue_in_app(app: &mut App, project_id: &ProjectId, issue_id: &str) -> bool {
    let Some(project) = app.find_project_mut(project_id) else {
        return false;
    };
    let Ok(issue) = crate::ops::find_issue_mut(&mut project.issues, issue_id) else {
        return false;
    };
    let removed_worktree = issue.worktree.clone();
    issue.mark_archived(crate::clock::unix_now());
    if let Some(worktree) = removed_worktree {
        project.forget_worktree(&worktree);
    }
    project.clamp_all_rows();
    project.mark_dirty();
    true
}

/// The delete prompt: what is being deleted, plus anything that makes it
/// costly (an orchestrator, links to other issues, a running session). None
/// when there is nothing to delete.
fn delete_confirm_message(project: &Project, issues: &[&Issue]) -> Option<String> {
    let running =
        |issue: &Issue| project.is_session_alive(&issue.session_name(&project.config.project_name));
    let mut details = Vec::new();
    let subject = match issues {
        [] => return None,
        [issue] => {
            if issue.kind == IssueKind::Orchestrator {
                details.push("orchestrator".to_string());
            }
            if issue.has_links() {
                details.push(format!("{} linked", issue.linked_issues.len()));
            }
            if running(issue) {
                details.push("session running".to_string());
            }
            format!("{}: {}", issue.id, issue.title)
        }
        _ => {
            let linked = issues.iter().filter(|issue| issue.has_links()).count();
            let live = issues.iter().filter(|issue| running(issue)).count();
            if linked > 0 {
                details.push(format!("{linked} with links"));
            }
            if live > 0 {
                details.push(format!("{live} running"));
            }
            count_of(issues.len(), "issue")
        }
    };
    let details = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    };
    Some(format!(
        "Delete {subject}{details}? y to delete, n to cancel"
    ))
}

/// Delete confirmed issues and record them as one undoable action. When the
/// deletes all succeeded (`kind` is Info), the status bar offers the undo.
pub fn delete_issues_from_app(
    app: &mut App,
    deletions: Vec<(ProjectId, String)>,
    kind: MessageKind,
) {
    // Deletes come from one confirm prompt, so they share a project.
    let Some(project_id) = deletions.first().map(|(project_id, _)| project_id.clone()) else {
        return;
    };
    let changes: Vec<Change> = deletions
        .iter()
        .filter_map(|(project_id, issue_id)| delete_issue_from_app(app, project_id, issue_id))
        .map(|entry| Change::Delete {
            issue_id: entry.issue.id,
            deleted_at: entry.deleted_at,
        })
        .collect();
    let label = match changes.as_slice() {
        [Change::Delete { issue_id, .. }] => format!("Deleted {issue_id}"),
        _ => format!("Deleted {}", count_of(changes.len(), "issue")),
    };
    let undo_message = format!("{} · u to undo", label);
    if undo::record(&mut app.undo, UndoEntry::new(project_id, label, changes))
        && kind == MessageKind::Info
    {
        app.show_message_for(undo_message, MessageKind::Info, UNDO_WINDOW);
    }
}

/// Move an issue to its project's deleted list. Returns the deleted entry.
pub fn delete_issue_from_app(
    app: &mut App,
    project_id: &ProjectId,
    issue_id: &str,
) -> Option<DeletedIssue> {
    let project = app.find_project_mut(project_id)?;
    let index = project
        .issues
        .iter()
        .position(|issue| issue.id.eq_ignore_ascii_case(issue_id))?;

    let entry = crate::ops::soft_delete(
        &mut project.issues,
        &mut project.deleted_issues,
        index,
        crate::clock::unix_now(),
    );
    project.clear_stale_link_filter();
    project.marked_issues.remove(&entry.issue.id.to_lowercase());
    project.clamp_all_rows();
    project.mark_dirty();
    Some(entry)
}

fn launch_session(
    issue: &Issue,
    config: &AppConfig,
) -> Result<agent::LaunchOutcome, crate::error::AppError> {
    // A real launch would run the test binary in a tmux pane and leave the
    // session behind.
    if cfg!(test) {
        return Err(crate::error::AppError::Tmux(
            "sessions are not launched under test".to_string(),
        ));
    }
    agent::launch_session(issue, config)
}

fn launch_and_report(key: LaunchKey, issue: Issue, config: AppConfig) -> ActionResult {
    match launch_session(&issue, &config) {
        Ok(outcome) => launch_result(key, issue, outcome),
        Err(e) => ActionResult {
            message: format!("Failed to launch: {e}"),
            message_kind: MessageKind::Error,
            launch: Some(LaunchReport::failed(key)),
            ..Default::default()
        },
    }
}

fn launch_result(key: LaunchKey, issue: Issue, outcome: agent::LaunchOutcome) -> ActionResult {
    let lost = outcome.replaced_lost_session;
    let (message, message_kind) = if lost {
        (
            format!(
                "Previous {} session for {} was gone, started a new one",
                issue.agent_kind, issue.id
            ),
            MessageKind::Warning,
        )
    } else {
        (
            format!("Session '{}' started", outcome.session_name),
            MessageKind::Info,
        )
    };
    // The status bar is hidden behind the popup that opens right away, so the
    // popup title repeats the news.
    let popup_title = lost.then(|| {
        format!(
            "{} (new session, the previous one was gone)",
            issue.popup_title()
        )
    });
    let forget_lost_session =
        (lost && outcome.agent_session_id.is_none()).then_some(issue.agent_kind);
    ActionResult {
        message,
        message_kind,
        popup_title,
        session_to_open: Some(outcome.session_name),
        launch: Some(LaunchReport {
            key,
            session: outcome.agent_session_id.map(|sid| LaunchedSession {
                agent: issue.agent_kind,
                kind: issue.kind,
                session_id: sid,
            }),
            forget_lost_session,
            setup_ran: outcome.setup_ran,
            briefed_kind: issue.kind_brief_pending.then_some(issue.kind),
        }),
        ..Default::default()
    }
}

/// Terminate a session and map the outcome to a user-facing `ActionResult`.
/// `killed_msg` is shown when a live session was killed, `absent_msg` when
/// there was none; the failure message is uniform across call sites.
pub fn terminate_to_result(
    project_root: &Path,
    session_name: &str,
    killed_msg: String,
    absent_msg: String,
) -> ActionResult {
    let (message, message_kind) = match agent::terminate_session(project_root, session_name) {
        Ok(true) => (killed_msg, MessageKind::Info),
        Ok(false) => (absent_msg, MessageKind::Info),
        Err(e) => (
            format!("Failed to kill session '{session_name}': {e}"),
            MessageKind::Error,
        ),
    };
    ActionResult {
        message,
        message_kind,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;

    use crate::types::WorktreeStatus;

    use super::*;
    use crate::app::{App, DialogField, InputMode};
    use crate::input::Action;
    use crate::test_support::{
        test_config, test_config_named, test_issue, test_issue_titled, test_linear_issue,
    };
    use crate::types::Column;

    fn test_app() -> App {
        let state = crate::config::AppState::default();
        // A project default prompt is set so the dialog tests catch it
        // leaking into an issue's own prompt.
        let config = AppConfig {
            default_prompt: Some("Check AGENTS.md for context.".to_string()),
            ..test_config()
        };
        let mut app = App::new(config, state);
        app.project_mut().available_agents = AgentKind::ALL.to_vec();
        app
    }

    fn stack_test_app(count: u32) -> App {
        use crate::types::{ChecksStatus, GithubStack, GithubStackPullRequest, PrState, PrStatus};
        let mut app = test_app();
        let project = app.project_mut();
        let mut members = Vec::new();
        for number in 1..=count {
            let pr = PrStatus {
                number,
                title: format!("Change {number}"),
                url: String::new(),
                author: "author".into(),
                state: PrState::Open,
                is_draft: false,
                checks: Some(ChecksStatus::Success),
                review: None,
                additions: 100,
                deletions: 20,
                head_branch: format!("branch-{number}"),
                is_cross_repository: false,
                merge_blocker: None,
                merge_queue: None,
                unresolved_threads: 0,
                unresolved_threads_by_you: 0,
                updated_at: String::new(),
            };
            members.push(GithubStackPullRequest {
                number,
                state: pr.state,
                is_draft: false,
                head_branch: pr.head_branch.clone(),
            });
            project
                .live
                .pr_statuses
                .insert(pr.head_branch.clone(), pr.clone());
            project.live.pr_statuses_by_number.insert(number, pr);
        }
        project.live.github_stacks.push(GithubStack {
            number: 42,
            url: String::new(),
            base_ref: "main".into(),
            open: true,
            pull_requests: members,
        });
        project.live.stacks_available = true;
        project.live.pr_poll_done = true;
        app.picker_tab = ImportSource::GitHub;
        app
    }

    #[test]
    fn github_picker_pins_attached_prs_and_keeps_focus_when_toggled() {
        let mut app = stack_test_app(4);
        app.project_mut()
            .live
            .pr_statuses_by_number
            .get_mut(&4)
            .unwrap()
            .state = crate::types::PrState::Merged;
        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        assert_eq!(
            app.filtered_github_prs()
                .iter()
                .map(|pr| pr.number)
                .collect::<Vec<_>>(),
            vec![4, 3, 2, 1]
        );
        app.close_overlay();
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.github_pr_links.push(LinkedGithubPr {
            number: 1,
            imported: false,
            import_source: None,
        });
        app.project_mut().issues.push(issue.clone());
        app.open_edit_dialog(&issue, 0, &ctx);
        app.open_attach_picker(ImportSource::GitHub, &ctx);
        assert_eq!(
            app.filtered_github_prs()
                .iter()
                .map(|pr| pr.number)
                .collect::<Vec<_>>(),
            vec![1, 4, 3, 2]
        );
        app.import_picker_mut().unwrap().selected = 3;
        act(&mut app, Action::LinearPickerSelect);
        assert_eq!(
            app.filtered_github_prs()
                .iter()
                .map(|pr| pr.number)
                .collect::<Vec<_>>(),
            vec![2, 1, 4, 3]
        );
        assert_eq!(app.import_picker().unwrap().selected, 0);
        act(&mut app, Action::LinearPickerSelect);
        assert_eq!(
            app.filtered_github_prs()
                .iter()
                .map(|pr| pr.number)
                .collect::<Vec<_>>(),
            vec![1, 4, 3, 2]
        );
        assert_eq!(app.import_picker().unwrap().selected, 3);
    }

    #[test]
    fn saved_prs_remain_editable_without_live_github_data() {
        let mut app = test_app();
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.github_pr_links = vec![
            LinkedGithubPr {
                number: 52617,
                imported: true,
                import_source: Some(PrImportSource::Authored),
            },
            LinkedGithubPr {
                number: 52618,
                imported: false,
                import_source: None,
            },
        ];
        app.project_mut().issues.push(issue.clone());
        let ctx = app.action_context();
        app.open_edit_dialog(&issue, 0, &ctx);
        assert_eq!(app.dialog().unwrap().github_prs, issue.github_pr_links);
        assert!(app.dialog().unwrap().github_available);
        app.open_attach_picker(ImportSource::GitHub, &ctx);
        assert_eq!(app.input_mode(), InputMode::LinearPicker);
        let entries = app.filtered_github_prs();
        assert_eq!(
            entries.iter().map(|entry| entry.number).collect::<Vec<_>>(),
            vec![52618, 52617]
        );
        assert!(entries.iter().all(|entry| entry.status.is_none()));
        app.close_overlay();
        act(&mut app, Action::DialogSubmit);
        assert_eq!(
            app.project().issues[0].github_pr_links,
            issue.github_pr_links
        );
        app.open_edit_dialog(&issue, 0, &ctx);
        app.open_attach_picker(ImportSource::GitHub, &ctx);
        act(&mut app, Action::LinearPickerSelect);
        app.close_overlay();
        act(&mut app, Action::DialogSubmit);
        assert_eq!(
            app.project().issues[0].github_pr_links,
            issue.github_pr_links[..1]
        );
        assert_eq!(app.project().linked_pr_numbers(), vec![52617]);
    }

    #[test]
    fn editing_with_partial_pr_data_preserves_all_links_and_metadata() {
        let mut app = stack_test_app(1);
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.github_pr_links = vec![
            LinkedGithubPr {
                number: 1,
                imported: true,
                import_source: Some(PrImportSource::ReviewRequested),
            },
            LinkedGithubPr {
                number: 2,
                imported: false,
                import_source: None,
            },
        ];
        app.project_mut().issues.push(issue.clone());
        let ctx = app.action_context();
        app.open_edit_dialog(&issue, 0, &ctx);
        act(&mut app, Action::DialogSubmit);
        assert_eq!(
            app.project().issues[0].github_pr_links,
            issue.github_pr_links
        );
        app.picker_tab = ImportSource::GitHub;
        app.open_import_picker(&ctx);
        assert_eq!(app.filtered_github_prs().len(), 2);
    }

    #[test]
    fn pr_icons_preserve_checks_review_and_draft_without_labels() {
        use crate::types::{ChecksStatus, ReviewDecision};
        let mut app = stack_test_app(1);
        let pr = app
            .project_mut()
            .live
            .pr_statuses_by_number
            .get_mut(&1)
            .unwrap();
        pr.checks = Some(ChecksStatus::Success);
        pr.review = Some(ReviewDecision::ChangesRequested);
        pr.is_draft = true;
        let spans = crate::ui::card::pr_spans(pr);
        assert_eq!(
            spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            " ✓ ● draft"
        );
        assert_eq!(spans[0].style.fg, Some(ratatui::style::Color::Green));
        assert_eq!(spans[1].style.fg, Some(ratatui::style::Color::Red));
    }

    #[test]
    fn stack_picker_enter_preserves_single_pr_and_ctrl_s_imports_stack_once() {
        let mut app = stack_test_app(3);
        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        act(&mut app, Action::LinearPickerSelect);
        assert_eq!(app.project().issues[0].pr_numbers(), vec![3]);
        assert_eq!(app.project().issues[0].github_stack, None);
        app.open_import_picker(&ctx);
        act(&mut app, Action::AttachStack);
        assert_eq!(app.project().issues[1].github_stack, Some(42));
        assert!(app.project().issues[1].github_pr_links.is_empty());
        app.open_import_picker(&ctx);
        act(&mut app, Action::AttachStack);
        assert_eq!(app.project().issues.len(), 2);
    }

    #[test]
    fn stack_dialog_attachment_is_cancelable_and_preserves_individual_links() {
        let mut app = stack_test_app(3);
        let ctx = app.action_context();
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.github_pr_links.push(LinkedGithubPr {
            number: 3,
            imported: false,
            import_source: None,
        });
        app.project_mut().issues.push(issue.clone());
        app.open_edit_dialog(&issue, 0, &ctx);
        app.open_attach_picker(ImportSource::GitHub, &ctx);
        act(&mut app, Action::AttachStack);
        assert_eq!(app.dialog().unwrap().github_stack, Some(42));
        assert_eq!(app.project().issues[0].github_stack, None);
        app.close_overlay();
        app.close_overlay();
        assert_eq!(app.project().issues[0], issue);
        app.open_edit_dialog(&issue, 0, &ctx);
        app.open_attach_picker(ImportSource::GitHub, &ctx);
        act(&mut app, Action::AttachStack);
        app.close_overlay();
        act(&mut app, Action::DialogSubmit);
        assert_eq!(app.project().issues[0].github_stack, Some(42));
        assert_eq!(app.project().issues[0].pr_numbers(), vec![3]);
    }

    #[test]
    fn stack_membership_updates_and_only_open_members_are_actionable() {
        use crate::types::PrState;
        let mut app = stack_test_app(4);
        let issue = Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::CodeReview)
        };
        let project = app.project_mut();
        project.live.github_stacks[0].pull_requests[0].state = PrState::Merged;
        project.live.github_stacks[0].pull_requests[1].state = PrState::Closed;
        assert_eq!(project.stack_open_numbers(&issue).unwrap(), vec![3, 4]);
        project.live.github_stacks[0].pull_requests.remove(2);
        assert_eq!(project.stack_open_numbers(&issue).unwrap(), vec![4]);
        assert_eq!(project.issue_pr_numbers(&issue), vec![1, 2, 4]);
        project.live.stacks_available = false;
        assert!(project.stack_open_numbers(&issue).is_err());
        project.live.stacks_available = true;
        project.live.github_stacks.clear();
        assert!(project.stack_open_numbers(&issue).is_err());
    }

    #[test]
    fn stack_checks_include_unknown_and_ignore_merged_members() {
        use crate::types::{ChecksStatus, PrState};
        let mut app = stack_test_app(5);
        let project = app.project_mut();
        project
            .live
            .pr_statuses_by_number
            .get_mut(&1)
            .unwrap()
            .checks = Some(ChecksStatus::Error);
        project
            .live
            .pr_statuses_by_number
            .get_mut(&2)
            .unwrap()
            .checks = Some(ChecksStatus::Pending);
        project
            .live
            .pr_statuses_by_number
            .get_mut(&3)
            .unwrap()
            .checks = None;
        project.live.github_stacks[0].pull_requests[4].state = PrState::Merged;
        assert_eq!(
            project.stack_checks(&project.live.github_stacks[0]).label(),
            "1 failed · 1 pending · 1 unknown · 1 passed"
        );
    }

    #[test]
    fn stack_attachment_suppresses_auto_import_of_members_and_survives_sync() {
        let mut app = stack_test_app(3);
        let issue = Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::CodeReview)
        };
        let project = app.project_mut();
        project.live.user_prs = project
            .live
            .pr_statuses_by_number
            .values()
            .cloned()
            .collect();
        project.issues.push(issue);
        project.sync_prs_as_issues();
        assert_eq!(project.issues.len(), 1);
        project.live.user_prs.clear();
        project.sync_prs_as_issues();
        assert_eq!(project.issues.len(), 1);
    }

    #[test]
    fn stack_details_loading_only_tracks_its_own_missing_statuses() {
        let mut app = stack_test_app(5);
        app.project_mut().issues.push(Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::Todo)
        });
        app.project_mut().live.pr_loading_more = true;
        act(&mut app, Action::ExpandStack);
        for missing in [false, true] {
            if missing {
                app.project_mut().live.pr_statuses_by_number.remove(&1);
                app.project_mut()
                    .live
                    .pr_statuses
                    .retain(|_, pr| pr.number != 1);
            }
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
            terminal
                .draw(|frame| crate::ui::stack_details::render(frame, &app))
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            let spinner: String = app
                .spinner_frame()
                .iter()
                .map(|filled| if *filled { '●' } else { '○' })
                .collect();
            assert_eq!(text.contains(&spinner), missing);
            assert!(!text.contains("loading"));
            if !missing {
                assert!(text.contains("CI:"));
            }
        }
    }

    #[test]
    fn github_spinner_uses_global_corner_and_stops_after_loading() {
        let mut app = stack_test_app(1);
        for (loading, missing_cli) in [(true, false), (false, false), (true, true)] {
            app.project_mut().live.pr_loading_more = loading;
            app.project_mut().live.gh_missing = missing_cli;
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 1)).unwrap();
            terminal
                .draw(|frame| crate::ui::status_bar::render_footer(frame, &app, frame.area()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let corner: String = (34..39).map(|x| buffer[(x, 0)].symbol()).collect();
            let spinner: String = app
                .spinner_frame()
                .iter()
                .map(|filled| if *filled { '●' } else { '○' })
                .collect();
            assert_eq!(corner == spinner, loading && !missing_cli);
        }
    }

    #[test]
    fn update_notice_cannot_overlap_global_loading_spinner() {
        let mut app = stack_test_app(1);
        app.project_mut().live.pr_loading_more = true;
        app.update_available = true;
        for width in [40, 160] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
            terminal
                .draw(|frame| crate::ui::status_bar::render_footer(frame, &app, frame.area()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let corner: String = (width - 6..width - 1)
                .map(|x| buffer[(x, 0)].symbol())
                .collect();
            let spinner: String = app
                .spinner_frame()
                .iter()
                .map(|filled| if *filled { '●' } else { '○' })
                .collect();
            assert_eq!(corner, spinner);
            assert_eq!(buffer[(width - 8, 0)].symbol(), " ");
            assert_eq!(buffer[(width - 7, 0)].symbol(), " ");
            if width == 160 {
                let text: String = (0..width - 6).map(|x| buffer[(x, 0)].symbol()).collect();
                assert!(text.contains("↑ Update Available"));
            }
        }
    }

    #[test]
    fn global_spinner_clears_between_requests_on_the_same_screen() {
        let mut app = stack_test_app(1);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 1)).unwrap();
        // Idle before first poll, initial fetch, batches, done, refresh, failure.
        for (done, refreshing, more, error, visible) in [
            (false, false, false, false, false),
            (false, true, false, false, true),
            (true, false, true, false, true),
            (true, false, false, false, false),
            (true, true, false, false, true),
            (true, false, false, true, false),
        ] {
            let live = &mut app.project_mut().live;
            live.pr_poll_done = done;
            live.pr_refreshing = refreshing;
            live.pr_loading_more = more;
            live.github_error = error.then(|| "Request failed".into());
            terminal
                .draw(|frame| crate::ui::status_bar::render_footer(frame, &app, frame.area()))
                .unwrap();
            let corner: String = (94..99)
                .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
                .collect();
            let spinner: String = app
                .spinner_frame()
                .iter()
                .map(|filled| if *filled { '●' } else { '○' })
                .collect();
            assert_eq!(corner == spinner, visible);
        }
    }

    #[test]
    fn github_picker_uses_spinner_without_hiding_errors() {
        let mut app = stack_test_app(1);
        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        app.picker_tab = ImportSource::GitHub;
        for loading in [true, false] {
            app.project_mut().live.pr_loading_more = loading;
            app.project_mut().live.github_error =
                (!loading).then(|| "GitHub authentication failed".into());
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
            terminal
                .draw(|frame| crate::ui::linear_picker::render_import_picker(frame, &app))
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            let spinner: String = app
                .spinner_frame()
                .iter()
                .map(|filled| if *filled { '●' } else { '○' })
                .collect();
            assert_eq!(text.contains(&spinner), loading);
            assert!(!text.contains("Loading"));
            assert_eq!(text.contains("GitHub authentication failed"), !loading);
        }
    }

    #[test]
    fn stack_attachment_survives_edit_and_serialization() {
        let mut app = stack_test_app(2);
        let issue = Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::Todo)
        };
        app.project_mut().issues.push(issue.clone());
        let ctx = app.action_context();
        app.open_edit_dialog(&issue, 0, &ctx);
        act(&mut app, Action::DialogSubmit);
        let json = serde_json::to_string(&app.project().issues[0]).unwrap();
        let saved: Issue = serde_json::from_str(&json).unwrap();
        assert_eq!(saved.github_stack, Some(42));
        app.project_mut().issues[0] = saved;
        act(&mut app, Action::ExpandStack);
        assert_eq!(app.input_mode(), InputMode::StackDetails);
        assert!(app.message().is_none());
    }

    #[test]
    fn expand_lists_linked_prs_without_a_stack() {
        let mut app = stack_test_app(3);
        app.project_mut().live.github_stacks.clear();
        app.project_mut().live.stacks_unsupported = true;
        if let Some(pr) = app.project_mut().live.pr_statuses_by_number.get_mut(&2) {
            pr.state = crate::types::PrState::Merged;
        }
        app.project_mut().issues.push(Issue {
            github_pr_links: (1..=3)
                .map(|number| LinkedGithubPr {
                    number,
                    imported: false,
                    import_source: None,
                })
                .collect(),
            ..test_issue("bork-1", Column::CodeReview)
        });
        app.project_mut().cursor.column = Column::CodeReview;
        act(&mut app, Action::ExpandStack);
        assert_eq!(app.input_mode(), InputMode::StackDetails);
        for _ in 0..5 {
            act(&mut app, Action::StackDown);
        }
        assert_eq!(app.stack_details().unwrap().selected, 2);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::stack_details::render(frame, &app))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("PRs · bork-1"), "{text}");
        assert!(text.contains("Change 3"), "{text}");
        assert!(text.contains("merged"), "{text}");
        let issue = app.project().issues[0].clone();
        assert_eq!(app.project().detail_open_numbers(&issue), Ok(vec![1, 3]));
    }

    #[test]
    fn opening_the_stack_details_keeps_a_failed_save_in_the_status_bar() {
        let mut app = stack_test_app(3);
        app.project_mut().issues.push(Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::Todo)
        });
        app.project_mut().mark_save_failed(
            "Couldn't save the bork board: read-only, retrying".into(),
            Instant::now() + Duration::from_secs(5),
        );

        act(&mut app, Action::ExpandStack);

        assert!(app.stack_details().is_some());
        assert!(screen(&app).contains("Couldn't save the bork board: read-only, retrying"));
    }

    #[test]
    fn stack_details_scrolls_large_stacks_and_handles_removed_issue() {
        let mut app = stack_test_app(120);
        let issue = Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::Todo)
        };
        app.project_mut().issues.push(issue);
        act(&mut app, Action::ExpandStack);
        for _ in 0..150 {
            act(&mut app, Action::StackDown);
        }
        assert_eq!(app.stack_details().unwrap().selected, 119);
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::ui::stack_details::render(frame, &app))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("#120"));
        assert!(text.contains("Esc:close"));
        assert!(!text.contains("#1 "));
        app.project_mut().issues.clear();
        act(&mut app, Action::StackUp);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert!(app.stack_details().is_none());
    }

    fn card_rows(app: &App, issue: &Issue, width: u16, size: crate::app::CardSize) -> Vec<String> {
        use crate::ui::card::{render_card, CardContext, CARD_HEIGHT, CARD_HEIGHT_MEDIUM};
        let height = match size {
            crate::app::CardSize::Full => CARD_HEIGHT,
            crate::app::CardSize::Medium => CARD_HEIGHT_MEDIUM,
        };
        let context = CardContext {
            issue,
            selected: true,
            marked: false,
            session_alive: false,
            agent_status: crate::types::AgentStatus::Idle,
            activity: None,
            git_status: None,
            ports: None,
            search_query: "",
            facts: crate::ui::card_facts::CardFacts::gather(app.project(), issue, None),
        };
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render_card(frame, &context, frame.area(), size))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn card_footer_keeps_links_left_without_shortcut_hints_in_both_layouts() {
        let app = stack_test_app(2);
        for size in [crate::app::CardSize::Full, crate::app::CardSize::Medium] {
            for kind in [
                IssueKind::Agentic,
                IssueKind::NonAgentic,
                IssueKind::Orchestrator,
            ] {
                let issue = Issue {
                    kind,
                    github_stack: Some(42),
                    linked_issues: vec!["bork-2".into()],
                    linear_links: vec![LinkedLinear {
                        id: "id".into(),
                        identifier: "DOCS-3902".into(),
                        url: String::new(),
                        imported: false,
                    }],
                    ..test_issue("bork-1", Column::Todo)
                };
                for width in [28, 44, 70] {
                    let rows = card_rows(&app, &issue, width, size);
                    let footer = &rows[rows.len() - 2];
                    assert!(footer.contains("∞1 ◈"), "{footer}");
                    assert!(!footer.contains("s expand"), "{footer}");
                    assert!(!rows[2].contains('∞'));
                    let kind_label = match kind {
                        IssueKind::Orchestrator => "orch",
                        IssueKind::NonAgentic => "todo",
                        IssueKind::Agentic => "",
                    };
                    if !kind_label.is_empty() {
                        assert!(rows[0].contains(&format!("bork-1 · {kind_label}")));
                        assert!(!rows[2].to_lowercase().contains(kind_label));
                    }
                    if width >= 44 {
                        assert!(footer.contains("DOCS-3902"));
                    }
                    if size == crate::app::CardSize::Full {
                        assert!(rows[3].contains("┌ #1"));
                    } else {
                        assert!(rows[3].contains("2 PRs"));
                    }
                }
            }
        }
    }

    #[test]
    fn individual_pr_card_hides_diff_for_draft_and_merged_prs() {
        let mut app = stack_test_app(1);
        let issue = Issue {
            github_pr_links: vec![LinkedGithubPr {
                number: 1,
                imported: false,
                import_source: None,
            }],
            ..test_issue("bork-1", Column::Todo)
        };
        for (draft, state) in [
            (false, crate::types::PrState::Open),
            (true, crate::types::PrState::Open),
            (false, crate::types::PrState::Merged),
        ] {
            let pr = app
                .project_mut()
                .live
                .pr_statuses_by_number
                .get_mut(&1)
                .unwrap();
            pr.is_draft = draft;
            pr.state = state;
            pr.additions = 182;
            pr.deletions = 7;
            let text = card_rows(&app, &issue, 70, crate::app::CardSize::Full).join("\n");
            assert_eq!(
                text.contains("+182/-7"),
                !draft && state != crate::types::PrState::Merged
            );
            assert_eq!(
                text.contains("merged"),
                state == crate::types::PrState::Merged
            );
            assert_eq!(text.contains("draft"), draft);
        }
    }

    #[test]
    fn github_card_distinguishes_loading_errors_and_optional_capabilities() {
        let mut app = stack_test_app(2);
        let issue = Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::Todo)
        };
        app.project_mut().live.github_stacks.clear();
        app.project_mut().live.stacks_available = false;
        app.project_mut().live.github_error = Some("network failed".into());
        for phase in 0..3 {
            let live = &mut app.project_mut().live;
            live.pr_poll_done = phase != 0;
            live.pr_refreshing = phase == 1;
            live.pr_loading_more = phase == 2;
            let text = card_rows(&app, &issue, 70, crate::app::CardSize::Full).join("\n");
            assert!(!text.contains("loading"));
            assert!(text.contains("Stack #42"));
            assert!(!text.contains("unavailable"));
        }
        app.project_mut().live.pr_loading_more = false;
        let text = card_rows(&app, &issue, 70, crate::app::CardSize::Full).join("\n");
        assert!(text.contains("unavailable"));
        app.project_mut().live.github_error = None;
        let text = card_rows(&app, &issue, 70, crate::app::CardSize::Full).join("\n");
        assert!(text.contains("not found"));
        for missing_cli in [false, true] {
            app.project_mut().live.gh_missing = missing_cli;
            app.project_mut().live.stacks_unsupported = !missing_cli;
            let text = card_rows(&app, &issue, 70, crate::app::CardSize::Full).join("\n");
            assert!(!text.contains("Stack"));
            assert!(!text.contains("s expand"));
            assert!(!text.contains("unavailable"));
        }
    }

    #[test]
    fn small_stack_card_shows_each_pr_without_hiding_draft_or_review() {
        use crate::types::{AgentStatus, ChecksStatus, ReviewDecision};
        let mut app = stack_test_app(2);
        for old_number in [1, 2] {
            let project = app.project_mut();
            let mut pr = project
                .live
                .pr_statuses_by_number
                .remove(&old_number)
                .unwrap();
            pr.number += 52616;
            pr.is_draft = old_number == 1;
            pr.checks = Some(ChecksStatus::Success);
            pr.review = Some(ReviewDecision::ChangesRequested);
            project.live.github_stacks[0].pull_requests[(old_number - 1) as usize].number =
                pr.number;
            project.live.pr_statuses_by_number.insert(pr.number, pr);
        }
        let issue = Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::Todo)
        };
        for width in [28, 44, 70] {
            let context = crate::ui::card::CardContext {
                issue: &issue,
                selected: true,
                marked: false,
                session_alive: false,
                agent_status: AgentStatus::Idle,
                activity: None,
                git_status: None,
                ports: None,
                search_query: "",
                facts: crate::ui::card_facts::CardFacts::gather(app.project(), &issue, None),
            };
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 7)).unwrap();
            terminal
                .draw(|frame| {
                    crate::ui::card::render_card(
                        frame,
                        &context,
                        frame.area(),
                        crate::app::CardSize::Full,
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let text = buffer
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(text.contains("┌ #52617 ✓ ● draft"));
            assert!(text.contains("└ #52618 ✓ ●"));
            assert!(!text.contains('ø'));
            assert!(!text.contains("CI:"));
            assert!(!text.contains("Stack #"));
            assert!(!text.contains("s expand"));
            for row in 1..6 {
                assert_eq!(buffer[(width - 1, row)].symbol(), "│");
            }
        }
    }

    #[test]
    fn large_stack_summary_stays_on_one_readable_line() {
        let mut app = stack_test_app(5);
        let issue = Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::Todo)
        };
        for pr in app.project_mut().live.pr_statuses_by_number.values_mut() {
            pr.checks = Some(crate::types::ChecksStatus::Pending);
        }
        for size in [crate::app::CardSize::Full, crate::app::CardSize::Medium] {
            for width in [28, 44, 70] {
                let rows = card_rows(&app, &issue, width, size);
                assert!(rows[3].contains("5 PRs · ◌ 5 pending"), "{}", rows[3]);
                assert!(!rows[3].contains('▸'));
                assert!(!rows[rows.len() - 2].contains("s expand"));
                if size == crate::app::CardSize::Full {
                    assert!(rows[4].trim_matches('│').trim().is_empty());
                }
            }
        }
    }

    #[test]
    fn stack_card_uses_summary_and_shows_refresh_failures() {
        use crate::types::{AgentStatus, ChecksStatus};
        let mut app = stack_test_app(12);
        let issue = Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::Todo)
        };
        app.project_mut()
            .live
            .pr_statuses_by_number
            .get_mut(&1)
            .unwrap()
            .checks = Some(ChecksStatus::Failure);
        for width in [28, 44, 70] {
            for available in [true, false] {
                app.project_mut().live.stacks_available = available;
                app.project_mut().live.github_error =
                    (!available).then(|| "GitHub failed".to_string());
                let project = app.project();
                let context = crate::ui::card::CardContext {
                    issue: &issue,
                    selected: true,
                    marked: false,
                    session_alive: false,
                    agent_status: AgentStatus::Idle,
                    activity: None,
                    git_status: None,
                    ports: None,
                    search_query: "",
                    facts: crate::ui::card_facts::CardFacts::gather(project, &issue, None),
                };
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 7)).unwrap();
                terminal
                    .draw(|frame| {
                        crate::ui::card::render_card(
                            frame,
                            &context,
                            frame.area(),
                            crate::app::CardSize::Full,
                        )
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let text = buffer
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert!(text.contains("12 PRs"));
                if available {
                    assert!(text.contains("failed") || text.contains("✗ 1"));
                } else {
                    assert!(text.contains("unavailable"));
                }
                assert!(!text.contains("+100"));
                for row in 1..6 {
                    assert_eq!(buffer[(width - 1, row)].symbol(), "│");
                }
            }
        }
    }

    // ================================================================
    // Dialog: prompt field stays empty on field navigation
    // ================================================================

    #[test]
    fn dialog_next_field_does_not_auto_fill_prompt() {
        let mut app = test_app();
        let ctx = app.action_context();
        app.open_dialog(&ctx);

        // Type a title (starts on Title field = 3 for Agentic with agents, no linear)
        handle_action(&mut app, Action::DialogChar('H'), &ctx, &test_channels());
        handle_action(&mut app, Action::DialogChar('i'), &ctx, &test_channels());

        // Move from title (field 3) to prompt (field 4)
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());

        let dialog = app.dialog().unwrap();
        assert_eq!(dialog.current_field(), DialogField::Prompt);
        assert_eq!(
            dialog.prompt_text(),
            "",
            "prompt should remain empty after navigating from title"
        );
    }

    #[test]
    fn dialog_next_field_preserves_user_typed_prompt() {
        let mut app = test_app();
        let ctx = app.action_context();
        app.open_dialog(&ctx);

        // Move to prompt field
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());

        // Type something in the prompt
        handle_action(&mut app, Action::DialogChar('g'), &ctx, &test_channels());
        handle_action(&mut app, Action::DialogChar('o'), &ctx, &test_channels());

        let dialog = app.dialog().unwrap();
        assert_eq!(dialog.prompt_text(), "go");
    }

    #[test]
    fn dialog_next_field_advances_through_all_fields() {
        let mut app = test_app();
        let ctx = app.action_context();
        app.open_dialog(&ctx);

        // Agentic with agents, no linear: Kind(0), Agent(1), Mode(2), Title(3), Prompt(4)
        // Starts on Title (field 3)
        assert_eq!(focused_field(&app), DialogField::Title);

        // Tab: Title(3) -> Prompt(4)
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Prompt);

        // Tab on last field (Prompt) wraps to Kind(0)
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Kind);
    }

    #[test]
    fn dialog_prev_field_goes_back() {
        let mut app = test_app();
        let ctx = app.action_context();
        app.open_dialog(&ctx);

        // Starts on Title (field 3). Advance to Prompt (field 4)
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Prompt);

        // Go back to Title (field 3)
        handle_action(&mut app, Action::DialogPrevField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Title);
    }

    #[test]
    fn dialog_prev_field_wraps_to_last_field() {
        let mut app = test_app();
        let ctx = app.action_context();
        app.open_dialog(&ctx);

        // Agentic with agents, no linear: Kind(0), Agent(1), Mode(2), Title(3), Prompt(4)
        // Starts on Title (field 3). Three Shift+Tabs -> Kind(0)
        handle_action(&mut app, Action::DialogPrevField, &ctx, &test_channels());
        handle_action(&mut app, Action::DialogPrevField, &ctx, &test_channels());

        handle_action(&mut app, Action::DialogPrevField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Kind);

        // One more Shift+Tab wraps to last field (Prompt = 4)
        handle_action(&mut app, Action::DialogPrevField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Prompt);
    }

    #[test]
    fn dialog_space_char_appended_to_prompt() {
        let mut app = test_app();
        let ctx = app.action_context();
        app.open_dialog(&ctx);

        // Move to prompt field
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());

        handle_action(&mut app, Action::DialogChar('a'), &ctx, &test_channels());
        handle_action(&mut app, Action::DialogChar(' '), &ctx, &test_channels());
        handle_action(&mut app, Action::DialogChar('b'), &ctx, &test_channels());

        assert_eq!(app.dialog().unwrap().prompt_text(), "a b");
    }

    #[test]
    fn dialog_cancel_closes_dialog() {
        let mut app = test_app();
        let ctx = app.action_context();
        app.open_dialog(&ctx);
        assert!(app.dialog().is_some());

        handle_action(&mut app, Action::DialogCancel, &ctx, &test_channels());
        assert!(app.dialog().is_none());
    }

    #[test]
    fn start_session_on_non_agentic_opens_edit_dialog() {
        let mut app = test_app();
        app.project_mut().issues.push(crate::types::Issue {
            kind: crate::types::IssueKind::NonAgentic,
            prompt: Some("scratch".to_string()),
            ..test_issue_titled("bork-1", "Manual task", Column::Todo)
        });

        let ctx = app.action_context();
        let post = handle_action(&mut app, Action::StartSession, &ctx, &test_channels());

        assert!(matches!(post, PostAction::None));
        assert_eq!(app.input_mode(), InputMode::Dialog);
    }

    #[test]
    fn start_session_on_agentic_starts_a_launch_without_popup() {
        let mut app = test_app();
        app.project_mut().issues.push(crate::types::Issue {
            worktree: Some("main".to_string()),
            ..test_issue_titled("bork-1", "Work", Column::Todo)
        });

        let ctx = app.action_context();
        let post = handle_action(&mut app, Action::StartSession, &ctx, &test_channels());

        assert!(matches!(post, PostAction::None));
        assert!(matches!(
            app.launches.get(&launch_key(&app, "bork-1")),
            Some(Launch::Running {
                open_popup: false,
                ..
            })
        ));
        assert!(app.is_busy_visible());
    }

    fn launch_key(app: &App, issue_id: &str) -> LaunchKey {
        LaunchKey::new(&app.focused_project, issue_id)
    }

    fn begin_open_launch(app: &mut App, issue_id: &str) -> LaunchKey {
        let key = launch_key(app, issue_id);
        assert!(app.begin_launch(key.clone(), "Title".to_string(), true));
        key
    }

    fn launch_report(key: &LaunchKey, session_id: &str) -> LaunchReport {
        LaunchReport {
            key: key.clone(),
            session: Some(LaunchedSession {
                agent: AgentKind::OpenCode,
                kind: IssueKind::Agentic,
                session_id: session_id.to_string(),
            }),
            forget_lost_session: None,
            setup_ran: true,
            briefed_kind: None,
        }
    }

    #[test]
    fn a_finished_launch_settles_the_owed_kind_brief() {
        let mut app = test_app();
        let mut issue = test_issue("bork-1", Column::InProgress);
        let _ = issue.set_kind(IssueKind::Orchestrator, true);
        app.project_mut().issues.push(issue);
        let key = begin_open_launch(&mut app, "bork-1");
        let mut report = LaunchReport::failed(key);
        report.briefed_kind = Some(IssueKind::Orchestrator);

        finish_launch(&mut app, report, true);

        assert!(!app.project().issues[0].kind_brief_pending);
    }

    #[test]
    fn finished_launch_records_the_session_and_shows_it() {
        let mut app = test_app();
        app.project_mut()
            .issues
            .push(test_issue("bork-1", Column::Todo));
        let key = begin_open_launch(&mut app, "bork-1");

        let shown = finish_launch(&mut app, launch_report(&key, "ses_new"), true);

        assert_eq!(shown.as_deref(), Some("Title"));
        let issue = &app.project().issues[0];
        assert_eq!(issue.current_session_id(), Some("ses_new"));
        assert!(issue.setup_ran);
        assert_eq!(issue.column, Column::InProgress);
        assert!(app.project().is_dirty());
        assert!(app.launches.is_empty());
    }

    #[test]
    fn failed_launch_ends_without_moving_or_showing_the_issue() {
        let mut app = test_app();
        app.project_mut()
            .issues
            .push(test_issue("bork-1", Column::Todo));
        let key = begin_open_launch(&mut app, "bork-1");

        let shown = finish_launch(&mut app, LaunchReport::failed(key), false);

        assert_eq!(shown, None);
        assert_eq!(app.project().issues[0].column, Column::Todo);
        assert!(app.launches.is_empty());
    }

    #[test]
    fn launch_killed_midway_discards_its_result() {
        let mut app = test_app();
        app.project_mut()
            .issues
            .push(test_issue("bork-1", Column::Todo));
        let key = begin_open_launch(&mut app, "bork-1");
        let project_id = app.focused_project.clone();
        app.invalidate_launch(&project_id, "bork-1");

        let shown = finish_launch(&mut app, launch_report(&key, "ses_dead"), true);

        assert_eq!(shown, None);
        let issue = &app.project().issues[0];
        assert_eq!(issue.current_session_id(), None);
        assert!(!issue.setup_ran);
        assert_eq!(issue.column, Column::Todo);
        assert!(app.launches.is_empty());
    }

    #[test]
    fn killing_an_idle_issue_does_not_poison_its_next_launch() {
        let mut app = test_app();
        app.project_mut()
            .issues
            .push(test_issue("bork-1", Column::Todo));
        let project_id = app.focused_project.clone();
        app.invalidate_launch(&project_id, "bork-1");
        let key = begin_open_launch(&mut app, "bork-1");

        finish_launch(&mut app, launch_report(&key, "ses_new"), true);

        assert_eq!(
            app.project().issues[0].current_session_id(),
            Some("ses_new")
        );
    }

    #[test]
    fn an_issue_launches_once_at_a_time() {
        let mut app = test_app();
        let key = begin_open_launch(&mut app, "bork-1");

        assert!(!app.begin_launch(key.clone(), "Again".to_string(), false));

        app.finish_launch(&key);
        assert!(app.begin_launch(key, "Again".to_string(), false));
    }

    #[test]
    fn launches_of_the_same_issue_id_in_two_projects_stay_apart() {
        let mut app = test_app();
        app.project_mut()
            .issues
            .push(test_issue("bork-1", Column::Todo));
        // A second checkout of the same project: same name, same issue ids.
        app.add_background_project(
            AppConfig {
                project_root: std::path::PathBuf::from("/tmp/test-bork-copy"),
                ..test_config()
            },
            crate::config::AppState {
                issues: vec![test_issue("bork-1", Column::Todo)],
                ..Default::default()
            },
        );
        let other_id = app.projects[1].id();
        let other_key = LaunchKey::new(&other_id, "bork-1");

        begin_open_launch(&mut app, "bork-1");
        assert!(app.begin_launch(other_key.clone(), "Other".to_string(), false));
        finish_launch(&mut app, launch_report(&other_key, "ses_other"), true);

        assert_eq!(app.projects[0].issues[0].current_session_id(), None);
        assert_eq!(
            app.projects[1].issues[0].current_session_id(),
            Some("ses_other")
        );
        assert!(app.is_launching(&launch_key(&app, "bork-1")));
        assert!(!app.is_launching(&other_key));
    }

    #[test]
    fn spinner_shows_while_a_launch_is_running() {
        let mut app = test_app();
        assert!(!app.is_busy_visible());

        let key = begin_open_launch(&mut app, "bork-1");
        assert!(app.is_busy_visible());

        app.busy_visible_since =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
        assert!(!app.tick_busy_visibility());
        assert!(app.is_busy_visible());

        app.finish_launch(&key);
        assert!(app.tick_busy_visibility());
        assert!(!app.is_busy_visible());
    }

    #[test]
    fn start_session_on_live_session_is_noop() {
        let mut app = test_app();
        app.project_mut().issues.push(crate::types::Issue {
            worktree: Some("main".to_string()),
            ..test_issue_titled("bork-1", "Work", Column::InProgress)
        });

        let session_name = app.project().issues[0].session_name(&app.project().config.project_name);
        app.project_mut().live.active_sessions.insert(session_name);

        let ctx = app.action_context();
        let post = handle_action(&mut app, Action::StartSession, &ctx, &test_channels());

        assert!(matches!(post, PostAction::None));
        assert_eq!(app.busy_count, 0);
    }

    #[test]
    fn pr_review_without_an_open_pr_warns_instead_of_opening_the_local_review() {
        let mut app = test_app();
        app.tools.tuicr = true;
        app.project_mut().issues.push(crate::types::Issue {
            worktree: Some("main".to_string()),
            ..test_issue_titled("bork-1", "Work", Column::Todo)
        });

        let ctx = app.action_context();
        let post = handle_action(&mut app, Action::OpenReviewPR, &ctx, &test_channels());

        assert!(matches!(post, PostAction::None));
        assert_eq!(app.busy_count, 0);
        assert_eq!(
            app.message(),
            Some(("No open PRs linked to this issue", MessageKind::Warning))
        );
    }

    #[test]
    fn open_session_on_non_agentic_opens_edit_dialog() {
        let mut app = test_app();
        app.project_mut().issues.push(crate::types::Issue {
            kind: crate::types::IssueKind::NonAgentic,
            prompt: Some("scratch".to_string()),
            ..test_issue_titled("bork-1", "Manual task", Column::Todo)
        });

        let ctx = app.action_context();
        let post = handle_action(&mut app, Action::OpenSession, &ctx, &test_channels());

        assert!(matches!(post, PostAction::None));
        assert_eq!(app.input_mode(), InputMode::Dialog);
        let dialog = app.dialog().expect("dialog should be open");
        assert_eq!(dialog.title_text(), "Manual task");
        assert_eq!(dialog.current_field(), DialogField::Title);
    }

    #[test]
    fn edit_dialog_does_not_inject_default_prompt() {
        let mut app = test_app();

        // Create an issue first
        app.project_mut().issues.push(crate::types::Issue {
            worktree: Some("main".to_string()),
            ..test_issue_titled("bork-1", "Test", Column::Todo)
        });

        // Open edit dialog
        let ctx = app.action_context();
        let issue = app.project().issues[0].clone();
        app.open_edit_dialog(&issue, 0, &ctx);

        // Move from title to prompt
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());

        let dialog = app.dialog().unwrap();
        assert_eq!(
            dialog.prompt_text(),
            "",
            "edit dialog prompt should stay empty when issue had no prompt"
        );
    }

    // ================================================================
    // Linear picker: import and navigation
    // ================================================================

    #[test]
    fn linear_picker_import_creates_issue_in_todo() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_issues =
            vec![test_linear_issue("uuid-1", "TEST-1", "First issue")];

        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        assert_eq!(app.input_mode(), crate::app::InputMode::LinearPicker);

        handle_action(&mut app, Action::LinearPickerSelect, &ctx, &test_channels());

        assert_eq!(app.input_mode(), crate::app::InputMode::Normal);
        assert_eq!(app.project().issues.len(), 1);
        assert_eq!(app.project().issues[0].id, "test-1");
        assert_eq!(app.project().issues[0].title, "First issue");
        assert_eq!(app.project().issues[0].column, Column::Todo);
        assert_eq!(app.project().issues[0].linear_links.len(), 1);
        assert_eq!(app.project().issues[0].linear_links[0].id, "uuid-1");
        assert_eq!(app.project().issues[0].linear_links[0].identifier, "TEST-1");
    }

    #[test]
    fn a_fresh_linear_import_follows_a_rename_made_before_its_first_poll() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_issues =
            vec![test_linear_issue("uuid-1", "TEST-1", "First issue")];
        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        handle_action(&mut app, Action::LinearPickerSelect, &ctx, &test_channels());
        // Quit and start again: the list the card was imported from is gone.
        app.project_mut().live.linear_issues.clear();

        let renamed = crate::external::linear::LinearPollResult {
            issues: vec![test_linear_issue("uuid-1", "TEST-1", "Renamed issue")],
            projects: Vec::new(),
            error: None,
        };
        assert!(app
            .project_mut()
            .apply_linear_poll(&renamed, &std::collections::HashSet::new()));

        assert_eq!(app.project().issues[0].title, "Renamed issue");
    }

    #[test]
    fn linear_picker_import_rejects_duplicate() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_issues =
            vec![test_linear_issue("uuid-1", "TEST-1", "First issue")];

        let ctx = app.action_context();

        // Import once
        app.open_import_picker(&ctx);
        handle_action(&mut app, Action::LinearPickerSelect, &ctx, &test_channels());
        assert_eq!(app.project().issues.len(), 1);

        // Try to import again (should show issue but reject the import)
        app.open_import_picker(&ctx);

        // The picker should still show the issue (visible but marked as imported)
        let filtered = app.filtered_linear_issues();
        assert_eq!(filtered.len(), 1);

        // Attempting to import should not create a duplicate
        handle_action(&mut app, Action::LinearPickerSelect, &ctx, &test_channels());
        assert_eq!(app.project().issues.len(), 1);
    }

    #[test]
    fn linear_picker_search_filters_issues() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_issues = vec![
            test_linear_issue("uuid-1", "TEST-1", "Login page"),
            test_linear_issue("uuid-2", "TEST-2", "Dashboard bug"),
        ];

        let ctx = app.action_context();
        app.open_import_picker(&ctx);

        // Type search
        handle_action(
            &mut app,
            Action::LinearPickerChar('l'),
            &ctx,
            &test_channels(),
        );
        handle_action(
            &mut app,
            Action::LinearPickerChar('o'),
            &ctx,
            &test_channels(),
        );
        handle_action(
            &mut app,
            Action::LinearPickerChar('g'),
            &ctx,
            &test_channels(),
        );

        let filtered = app.filtered_linear_issues();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].identifier, "TEST-1");
    }

    #[test]
    fn linear_picker_navigation() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_issues = vec![
            test_linear_issue("uuid-1", "TEST-1", "First"),
            test_linear_issue("uuid-2", "TEST-2", "Second"),
            test_linear_issue("uuid-3", "TEST-3", "Third"),
        ];

        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        assert_eq!(app.import_picker().unwrap().selected, 0);

        handle_action(&mut app, Action::LinearPickerDown, &ctx, &test_channels());
        assert_eq!(app.import_picker().unwrap().selected, 1);

        handle_action(&mut app, Action::LinearPickerDown, &ctx, &test_channels());
        assert_eq!(app.import_picker().unwrap().selected, 2);

        // Should not go past the last item
        handle_action(&mut app, Action::LinearPickerDown, &ctx, &test_channels());
        assert_eq!(app.import_picker().unwrap().selected, 2);

        handle_action(&mut app, Action::LinearPickerUp, &ctx, &test_channels());
        assert_eq!(app.import_picker().unwrap().selected, 1);
    }

    #[test]
    fn linear_picker_close_restores_normal() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_issues = vec![test_linear_issue("uuid-1", "TEST-1", "First")];

        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        handle_action(&mut app, Action::LinearPickerClose, &ctx, &test_channels());

        assert_eq!(app.input_mode(), crate::app::InputMode::Normal);
        assert!(app.import_picker().is_none());
        assert_eq!(app.project().issues.len(), 0);
    }

    // ================================================================
    // Dialog with Linear field: tab-through wraps
    // ================================================================

    #[test]
    fn edit_dialog_with_linear_tabs_through_and_wraps() {
        let mut app = test_app();
        app.tools.linear = true;

        app.project_mut()
            .issues
            .push(test_issue_titled("bork-1", "Test issue", Column::Todo));

        let ctx = app.action_context();
        let issue = app.project().issues[0].clone();
        app.open_edit_dialog(&issue, 0, &ctx);

        // Agentic + agents + linear: Kind, Linear, Agent, Mode, Title, Prompt
        assert_eq!(focused_field(&app), DialogField::Title);
        assert_eq!(app.dialog().unwrap().ordered_fields().len(), 6);

        // Tab: Title -> Prompt
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Prompt);

        // Tab on Prompt (last field) wraps to Kind(0)
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Kind);
    }

    #[test]
    fn edit_dialog_with_linear_tab_wraps_without_issues_loaded() {
        let mut app = test_app();
        app.tools.linear = true;
        // No linear issues loaded
        app.project_mut().live.linear_issues = vec![];

        app.project_mut()
            .issues
            .push(test_issue_titled("bork-1", "Test issue", Column::Todo));

        let ctx = app.action_context();
        let issue = app.project().issues[0].clone();
        app.open_edit_dialog(&issue, 0, &ctx);

        // Agentic + agents + linear: Kind(0), Agent(1), Mode(2), Linear(3), Title(4), Prompt(5)
        // Starts on Title(4). Tab to Prompt(5), then tab wraps.
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Prompt);

        // Tab on Prompt (last field) wraps to Kind(0)
        handle_action(&mut app, Action::DialogNextField, &ctx, &test_channels());
        assert_eq!(focused_field(&app), DialogField::Kind);
    }

    fn render_dialog_text(app: &App) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| crate::ui::dialog::render_dialog(frame, app))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn projects_field_shows_why_nothing_can_be_attached() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_error = Some("linear api failed: no API key".into());
        let mut issue = test_issue_titled("bork-1", "Orchestrate", Column::Todo);
        let _ = issue.set_kind(IssueKind::Orchestrator, true);
        app.project_mut().issues.push(issue);

        let ctx = app.action_context();
        let issue = app.project().issues[0].clone();
        app.open_edit_dialog(&issue, 0, &ctx);
        let dialog = app.dialog_mut().unwrap();
        dialog.focused = DialogField::LinearProject;

        handle_action(&mut app, Action::DialogChar(' '), &ctx, &test_channels());

        assert_eq!(app.input_mode(), crate::app::InputMode::Dialog);
        assert!(render_dialog_text(&app)
            .contains("Linear projects unavailable: linear api failed: no API key"));
    }

    #[test]
    fn projects_field_opens_picker_on_projects_tab() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_issues = vec![test_linear_issue("uuid-1", "TEST-1", "First")];
        app.project_mut().live.linear_projects = vec![LinearProject {
            id: "proj-1".into(),
            slug: "abc123".into(),
            name: "Roadmap".into(),
            url: "https://linear.app/x/project/roadmap-abc123".into(),
            status_name: "Started".into(),
        }];
        let mut issue = test_issue_titled("bork-1", "Orchestrate", Column::Todo);
        let _ = issue.set_kind(IssueKind::Orchestrator, true);
        app.project_mut().issues.push(issue);

        let ctx = app.action_context();
        let issue = app.project().issues[0].clone();
        app.open_edit_dialog(&issue, 0, &ctx);
        let dialog = app.dialog_mut().unwrap();
        dialog.focused = DialogField::LinearProject;
        assert!(render_dialog_text(&app).contains("Space:attach"));

        handle_action(&mut app, Action::DialogChar(' '), &ctx, &test_channels());
        assert_eq!(app.input_mode(), crate::app::InputMode::LinearPicker);
        assert_eq!(app.picker_tab, ImportSource::LinearProject);

        handle_action(&mut app, Action::LinearPickerSelect, &ctx, &test_channels());
        handle_action(&mut app, Action::LinearPickerClose, &ctx, &test_channels());
        handle_action(&mut app, Action::DialogSubmit, &ctx, &test_channels());

        let names: Vec<&str> = app.project().issues[0]
            .linear_projects
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, vec!["Roadmap"]);
    }

    #[test]
    fn the_attach_picker_opens_on_the_tab_asked_for_not_the_remembered_one() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_issues = vec![test_linear_issue("uuid-1", "TEST-1", "First")];
        app.project_mut().github_available = true;
        let ctx = app.action_context();

        app.open_dialog(&ctx);
        app.open_attach_picker(ImportSource::GitHub, &ctx);
        assert_eq!(app.picker_tab, ImportSource::GitHub);
        app.close_overlay();

        // GitHub is the remembered tab now, and Linear is still what opens.
        app.open_attach_picker(ImportSource::Linear, &ctx);
        assert_eq!(app.input_mode(), InputMode::LinearPicker);
        assert_eq!(app.picker_tab, ImportSource::Linear);
    }

    #[test]
    fn edit_dialog_with_linear_shift_enter_submits_from_any_field() {
        let mut app = test_app();
        app.tools.linear = true;

        app.project_mut()
            .issues
            .push(test_issue_titled("bork-1", "Test issue", Column::Todo));

        let ctx = app.action_context();
        let issue = app.project().issues[0].clone();
        app.open_edit_dialog(&issue, 0, &ctx);

        // Starts on Title. Shift+Enter should submit from any field.
        assert_eq!(focused_field(&app), DialogField::Title);

        handle_action(&mut app, Action::DialogSubmit, &ctx, &test_channels());
        assert_eq!(app.input_mode(), crate::app::InputMode::Normal);
        assert!(app.dialog().is_none());
    }

    #[test]
    fn untouched_dialog_keeps_concurrent_agent_change() {
        let mut app = test_app();
        app.project_mut()
            .issues
            .push(test_issue_titled("bork-1", "Test issue", Column::Todo));

        let ctx = app.action_context();
        let issue = app.project().issues[0].clone();
        app.open_edit_dialog(&issue, 0, &ctx);

        // While the dialog is open, a CLI edit lands via the state merge and
        // switches the issue's agent to something else.
        let concurrent_agent = if issue.agent_kind == AgentKind::Claude {
            AgentKind::OpenCode
        } else {
            AgentKind::Claude
        };
        let _ = app.project_mut().issues[0].set_agent_kind(concurrent_agent);
        app.project_mut().issues[0]
            .sessions
            .insert(concurrent_agent, "ses_live".to_string());

        // Submitting the untouched dialog must not write its stale agent
        // back over the concurrent change (or kill the live session).
        handle_action(&mut app, Action::DialogSubmit, &ctx, &test_channels());
        assert_eq!(app.project().issues[0].agent_kind, concurrent_agent);
        assert_eq!(
            app.project().issues[0].current_session_id(),
            Some("ses_live")
        );
    }

    fn open_dialog_on_agent_field(app: &mut App) -> ActionContext {
        let ctx = app.action_context();
        let issue = app.project().issues[0].clone();
        app.open_edit_dialog(&issue, 0, &ctx);
        let dialog = app.dialog_mut().unwrap();
        dialog.focused = DialogField::Agent;
        ctx
    }

    /// Save the open edit dialog as `kind` and return the result of the
    /// thread that tells the agent.
    fn save_dialog_with_kind(app: &mut App, ctx: &ActionContext, kind: IssueKind) -> ActionResult {
        app.dialog_mut().unwrap().kind = kind;
        let (action_tx, action_rx) = mpsc::channel();
        let ch = ActionChannels {
            action_tx: &action_tx,
            ..test_channels()
        };
        handle_action(app, Action::DialogSubmit, ctx, &ch);
        action_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the brief thread reports back")
    }

    fn app_editing_issue_with_worktree() -> (App, ActionContext) {
        let mut app = test_app();
        let mut issue = issue_with_two_sessions();
        issue.worktree = Some("bork-1-wip".to_string());
        app.project_mut().issues.push(issue);
        let ctx = app.action_context();
        let issue = app.project().issues[0].clone();
        app.open_edit_dialog(&issue, 0, &ctx);
        (app, ctx)
    }

    #[test]
    fn converting_to_an_orchestrator_keeps_the_session_and_owes_a_brief() {
        let (mut app, ctx) = app_editing_issue_with_worktree();

        let result = save_dialog_with_kind(&mut app, &ctx, IssueKind::Orchestrator);

        let issue = &app.project().issues[0];
        assert_eq!(issue.kind, IssueKind::Orchestrator);
        assert_eq!(issue.current_session_id(), Some("ses_old"));
        assert!(app.session_resets.is_empty(), "no session kill was started");
        // No session is live in the test tmux server, so the brief waits
        // for the next launch.
        assert!(result.kind_brief_delivered.is_none());
        assert!(issue.kind_brief_pending);
        // The git poller never reported on the worktree, so it stays.
        assert_eq!(issue.worktree.as_deref(), Some("bork-1-wip"));
    }

    #[test]
    fn converting_to_an_orchestrator_unlinks_a_clean_worktree() {
        let (mut app, ctx) = app_editing_issue_with_worktree();
        app.project_mut()
            .live
            .worktree_statuses
            .insert("bork-1-wip".to_string(), WorktreeStatus::default());

        save_dialog_with_kind(&mut app, &ctx, IssueKind::Orchestrator);

        assert!(app.project().issues[0].worktree.is_none());
    }

    #[test]
    fn converting_to_an_orchestrator_keeps_a_worktree_with_uncommitted_changes() {
        let (mut app, ctx) = app_editing_issue_with_worktree();
        app.project_mut().live.worktree_statuses.insert(
            "bork-1-wip".to_string(),
            WorktreeStatus {
                staged: 0,
                unstaged: 2,
            },
        );

        save_dialog_with_kind(&mut app, &ctx, IssueKind::Orchestrator);

        assert_eq!(
            app.project().issues[0].worktree.as_deref(),
            Some("bork-1-wip")
        );
    }

    #[test]
    fn a_delivered_brief_is_no_longer_owed() {
        let mut app = test_app();
        let mut issue = issue_with_two_sessions();
        let _ = issue.set_kind(IssueKind::Orchestrator, true);
        app.project_mut().issues.push(issue);
        let key = LaunchKey::new(&app.project().id(), "bork-1");

        finish_kind_brief(&mut app, &key);

        assert!(!app.project().issues[0].kind_brief_pending);
    }

    fn issue_with_two_sessions() -> Issue {
        let mut issue = test_issue_titled("bork-1", "Test issue", Column::Todo);
        issue
            .sessions
            .insert(issue.agent_kind, "ses_old".to_string());
        // The second agent's has_session reads its real session dir, so these
        // tests never assert on its resume marker.
        issue
            .sessions
            .insert(AgentKind::Codex, "ses_other".to_string());
        issue
    }

    fn focus_agent(app: &mut App, agent: AgentKind) {
        app.dialog_mut().unwrap().agent_kind = agent;
    }

    #[test]
    fn forgetting_current_session_kills_live_session() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let session_name = app.project().issues[0].session_name("bork");
        app.project_mut()
            .live
            .active_sessions
            .insert(session_name.clone());
        let ctx = open_dialog_on_agent_field(&mut app);

        handle_action(&mut app, Action::DialogBackspace, &ctx, &test_channels());
        save_dialog_and_finish_reset(&mut app, &ctx);

        assert!(!app.project().live.active_sessions.contains(&session_name));
    }

    fn save_dialog_and_finish_reset(app: &mut App, ctx: &ActionContext) {
        let (action_tx, action_rx) = mpsc::channel();
        let ch = ActionChannels {
            action_tx: &action_tx,
            ..test_channels()
        };
        handle_action(app, Action::DialogSubmit, ctx, &ch);
        let result = action_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the session kill reports back");
        app.end_busy();
        app.show_message(result.message, result.message_kind);
        finish_session_reset(app, result.session_reset.expect("a session reset"));
    }

    #[test]
    fn saving_an_edit_that_resets_the_session_does_not_wait_for_the_kill() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let ctx = open_dialog_on_agent_field(&mut app);
        handle_action(&mut app, Action::DialogBackspace, &ctx, &test_channels());
        let (action_tx, action_rx) = mpsc::channel();
        let ch = ActionChannels {
            action_tx: &action_tx,
            ..test_channels()
        };

        handle_action(&mut app, Action::DialogSubmit, &ctx, &ch);

        assert_eq!(app.input_mode(), InputMode::Normal);
        assert_eq!(app.busy_count, 1);
        assert_eq!(
            app.message(),
            Some(("Resetting the session of bork-1...", MessageKind::Info))
        );
        assert_eq!(
            app.project().issues[0].current_session_id(),
            Some("ses_old")
        );

        // The issue can't launch onto the session that is being killed.
        handle_action(&mut app, Action::StartSession, &ctx, &ch);
        assert!(app.launches.is_empty());
        assert_eq!(
            app.message().unwrap().0,
            "Session is being reset, try again in a moment"
        );

        app.clear_message();
        handle_action(&mut app, Action::EditIssue, &ctx, &ch);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert_eq!(
            app.message().unwrap().0,
            "Session is being reset, try again in a moment"
        );

        let result = action_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        finish_session_reset(&mut app, result.session_reset.unwrap());

        assert_eq!(app.project().issues[0].current_session_id(), None);
        assert_eq!(
            app.message().unwrap().0,
            "Updated bork-1 (next launch starts a new session)"
        );
        assert!(app.session_resets.is_empty());
    }

    #[test]
    fn quitting_during_a_session_reset_still_applies_the_edit() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let ctx = open_dialog_on_agent_field(&mut app);
        handle_action(&mut app, Action::DialogBackspace, &ctx, &test_channels());
        let (action_tx, action_rx) = mpsc::channel();
        let ch = ActionChannels {
            action_tx: &action_tx,
            ..test_channels()
        };
        handle_action(&mut app, Action::DialogSubmit, &ctx, &ch);

        let dropped = finish_pending_session_resets(&mut app, &action_rx, Duration::from_secs(5));

        assert_eq!(dropped, Vec::<String>::new());
        assert!(app.session_resets.is_empty());
        assert_eq!(app.project().issues[0].current_session_id(), None);
    }

    #[test]
    fn quitting_reports_an_edit_dropped_by_a_failed_session_kill() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let key = launch_key(&app, "bork-1");
        app.session_resets.insert(key.clone());
        let (action_tx, action_rx) = mpsc::channel();
        action_tx
            .send(ActionResult {
                message: "Failed to reset session: tmux is gone".into(),
                message_kind: MessageKind::Error,
                session_reset: Some(SessionReset {
                    key,
                    session_name: "bork-bork-1".into(),
                    edit: None,
                }),
                ..Default::default()
            })
            .unwrap();

        let dropped = finish_pending_session_resets(&mut app, &action_rx, Duration::from_secs(5));

        assert_eq!(
            dropped,
            ["The edit of bork-1 was dropped. Failed to reset session: tmux is gone"]
        );
        assert_eq!(
            app.project().issues[0].current_session_id(),
            Some("ses_old")
        );
    }

    #[test]
    fn quitting_reports_an_edit_whose_session_reset_did_not_finish_in_time() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let key = launch_key(&app, "bork-1");
        app.session_resets.insert(key);
        let (_action_tx, action_rx) = mpsc::channel();

        let dropped = finish_pending_session_resets(&mut app, &action_rx, Duration::ZERO);

        assert_eq!(
            dropped,
            ["The edit of bork-1 was dropped. Its session was still being reset at quit"]
        );
    }

    #[test]
    fn enter_during_a_session_reset_does_not_open_the_dying_session() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let session_name = app.project().issues[0].session_name("bork");
        app.project_mut().live.active_sessions.insert(session_name);
        let key = launch_key(&app, "bork-1");
        app.session_resets.insert(key);
        let ctx = app.action_context();

        let post = handle_action(&mut app, Action::OpenSession, &ctx, &test_channels());

        assert!(matches!(post, PostAction::None));
        assert_eq!(
            app.message().unwrap().0,
            "Session is being reset, try again in a moment"
        );
    }

    #[test]
    fn a_failed_session_kill_drops_the_edit_and_frees_the_issue() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let key = launch_key(&app, "bork-1");
        app.session_resets.insert(key.clone());

        finish_session_reset(
            &mut app,
            SessionReset {
                key: key.clone(),
                session_name: "bork-bork-1".to_string(),
                edit: None,
            },
        );

        assert_eq!(
            app.project().issues[0].current_session_id(),
            Some("ses_old")
        );
        assert!(!app.project().is_dirty());
        assert!(app.begin_launch(key, "Title".to_string(), false));
    }

    #[test]
    fn edit_dialog_opens_before_the_lost_session_search_is_done() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let (action_tx, action_rx) = mpsc::channel();
        let ch = ActionChannels {
            action_tx: &action_tx,
            ..test_channels()
        };
        let ctx = app.action_context();

        handle_action(&mut app, Action::EditIssue, &ctx, &ch);

        assert_eq!(app.input_mode(), InputMode::Dialog);
        assert!(app.dialog().unwrap().lost_sessions.is_empty());
        assert_eq!(app.busy_count, 1);
        let lost = action_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .lost_sessions
            .expect("the search reports back");
        assert_eq!(lost.project_id, app.focused_project);
        assert_eq!(lost.issue_id, "bork-1");
        // OpenCode can't tell, so its session is never reported lost.
        assert!(!lost.sessions.contains_key(&AgentKind::OpenCode));
    }

    #[test]
    fn edit_dialog_without_sessions_starts_no_search() {
        let mut app = test_app();
        app.project_mut()
            .issues
            .push(test_issue("bork-1", Column::Todo));

        act(&mut app, Action::EditIssue);

        assert_eq!(app.input_mode(), InputMode::Dialog);
        assert_eq!(app.busy_count, 0);
    }

    fn lost_codex_session(app: &App, issue_id: &str) -> LostSessions {
        LostSessions {
            project_id: app.focused_project.clone(),
            issue_id: issue_id.to_string(),
            sessions: BTreeMap::from([(AgentKind::Codex, "ses_other".to_string())]),
        }
    }

    #[test]
    fn lost_sessions_lose_their_resume_marker_in_the_open_dialog() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        open_dialog_on_agent_field(&mut app);
        let sessions = app.project().issues[0].sessions.clone();
        assert!(app
            .dialog()
            .unwrap()
            .shows_session(AgentKind::Codex, &sessions));

        let lost = lost_codex_session(&app, "bork-1");
        apply_lost_sessions(&mut app, lost);

        assert!(!app
            .dialog()
            .unwrap()
            .shows_session(AgentKind::Codex, &sessions));
    }

    #[test]
    fn lost_sessions_of_another_issue_are_ignored() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        open_dialog_on_agent_field(&mut app);

        let lost = lost_codex_session(&app, "bork-2");
        apply_lost_sessions(&mut app, lost);
        assert!(app.dialog().unwrap().lost_sessions.is_empty());

        app.close_overlay();
        let lost = lost_codex_session(&app, "bork-1");
        apply_lost_sessions(&mut app, lost);
        assert!(app.dialog().is_none());
    }

    #[test]
    fn forgetting_other_agent_session_keeps_live_session() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let session_name = app.project().issues[0].session_name("bork");
        app.project_mut()
            .live
            .active_sessions
            .insert(session_name.clone());
        let ctx = open_dialog_on_agent_field(&mut app);

        // Move the picker to Codex, forget its session, then move back.
        focus_agent(&mut app, AgentKind::Codex);
        handle_action(&mut app, Action::DialogBackspace, &ctx, &test_channels());
        focus_agent(&mut app, AgentKind::OpenCode);
        handle_action(&mut app, Action::DialogSubmit, &ctx, &test_channels());

        let issue = &app.project().issues[0];
        assert!(!issue.sessions.contains_key(&AgentKind::Codex));
        assert_eq!(issue.current_session_id(), Some("ses_old"));
        assert!(app.project().live.active_sessions.contains(&session_name));
    }

    #[test]
    fn forgetting_live_session_waits_for_in_flight_launch() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        begin_open_launch(&mut app, "bork-1");
        let ctx = open_dialog_on_agent_field(&mut app);

        handle_action(&mut app, Action::DialogBackspace, &ctx, &test_channels());
        handle_action(&mut app, Action::DialogSubmit, &ctx, &test_channels());

        assert_eq!(app.message().unwrap().1, MessageKind::Warning);
        assert_eq!(app.project().issues[0].sessions.len(), 2);
    }

    #[test]
    fn forgetting_agent_without_session_saves_during_launch() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        begin_open_launch(&mut app, "bork-1");
        let ctx = open_dialog_on_agent_field(&mut app);

        focus_agent(&mut app, AgentKind::Pi);
        handle_action(&mut app, Action::DialogBackspace, &ctx, &test_channels());
        focus_agent(&mut app, AgentKind::OpenCode);
        handle_action(&mut app, Action::DialogSubmit, &ctx, &test_channels());

        assert_eq!(app.message().unwrap().1, MessageKind::Info);
        assert_eq!(app.project().issues[0].sessions.len(), 2);
    }

    fn launch_result_for(agent_session_id: Option<&str>, lost: bool) -> ActionResult {
        let issue = test_issue("bork-1", Column::InProgress);
        let key = LaunchKey::new(&test_config().project_root, "bork-1");
        let outcome = agent::LaunchOutcome {
            session_name: "bork-bork-1".to_string(),
            agent_session_id: agent_session_id.map(str::to_string),
            setup_ran: false,
            replaced_lost_session: lost,
        };
        launch_result(key, issue, outcome)
    }

    #[test]
    fn launch_result_reports_replaced_lost_session() {
        let result = launch_result_for(Some("new-id"), true);

        assert_eq!(result.message_kind, MessageKind::Warning);
        assert!(result.message.contains("was gone"));
        assert!(result
            .popup_title
            .as_deref()
            .is_some_and(|title| title.contains("previous one was gone")));
        let report = result.launch.unwrap();
        assert_eq!(report.forget_lost_session, None);
        assert_eq!(report.session.unwrap().session_id, "new-id");
    }

    #[test]
    fn launch_result_forgets_lost_session_without_new_id() {
        let report = launch_result_for(None, true).launch.unwrap();

        assert_eq!(report.forget_lost_session, Some(AgentKind::OpenCode));
    }

    #[test]
    fn launch_result_normal_launch_is_quiet() {
        let result = launch_result_for(Some("id"), false);

        assert_eq!(result.message_kind, MessageKind::Info);
        assert_eq!(result.popup_title, None);
        assert_eq!(result.launch.unwrap().forget_lost_session, None);
    }

    #[test]
    fn backspace_on_agent_field_forgets_current_session_on_save() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let ctx = open_dialog_on_agent_field(&mut app);
        let agent = app.project().issues[0].agent_kind;

        handle_action(&mut app, Action::DialogBackspace, &ctx, &test_channels());
        assert!(!app
            .dialog()
            .unwrap()
            .shows_session(agent, &app.project().issues[0].sessions));
        // Nothing is dropped until the dialog is saved.
        assert_eq!(
            app.project().issues[0].current_session_id(),
            Some("ses_old")
        );

        save_dialog_and_finish_reset(&mut app, &ctx);
        let issue = &app.project().issues[0];
        assert_eq!(issue.current_session_id(), None);
        assert_eq!(issue.sessions.len(), 1);
    }

    #[test]
    fn new_session_after_lost_one_shows_resume_marker() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        open_dialog_on_agent_field(&mut app);
        let agent = app.project().issues[0].agent_kind;
        app.dialog_mut()
            .unwrap()
            .lost_sessions
            .insert(agent, "ses_old".to_string());
        assert!(!app
            .dialog()
            .unwrap()
            .shows_session(agent, &app.project().issues[0].sessions));

        // A background launch replaced the lost session while the dialog was up.
        app.project_mut().issues[0]
            .sessions
            .insert(agent, "ses_new".to_string());
        assert!(app
            .dialog()
            .unwrap()
            .shows_session(agent, &app.project().issues[0].sessions));
    }

    #[test]
    fn cancel_after_backspace_keeps_session() {
        let mut app = test_app();
        app.project_mut().issues.push(issue_with_two_sessions());
        let ctx = open_dialog_on_agent_field(&mut app);

        handle_action(&mut app, Action::DialogBackspace, &ctx, &test_channels());
        handle_action(&mut app, Action::DialogCancel, &ctx, &test_channels());
        assert_eq!(
            app.project().issues[0].current_session_id(),
            Some("ses_old")
        );
    }

    // ================================================================
    // Normal mode: navigation
    // ================================================================

    fn app_with_issues() -> App {
        let mut app = test_app();
        app.project_mut()
            .issues
            .push(test_issue("bork-1", Column::Todo));
        app.project_mut()
            .issues
            .push(test_issue("bork-2", Column::Todo));
        app.project_mut()
            .issues
            .push(test_issue("bork-3", Column::InProgress));
        app
    }

    fn test_channels() -> ActionChannels<'static> {
        // Leak the senders so the references are 'static for test convenience.
        // The receivers are dropped, but that's fine — sends just return Err.
        ActionChannels {
            action_tx: Box::leak(Box::new(mpsc::channel().0)),
            pr_wake_tx: Box::leak(Box::new(mpsc::channel().0)),
            linear_wake_tx: Box::leak(Box::new(mpsc::channel().0)),
            backup_wake_tx: Box::leak(Box::new(mpsc::channel().0)),
            git_wake_tx: Box::leak(Box::new(mpsc::channel().0)),
            reload_tx: Box::leak(Box::new(mpsc::channel().0)),
        }
    }

    fn focused_field(app: &App) -> DialogField {
        app.dialog().unwrap().current_field()
    }

    fn act(app: &mut App, action: Action) -> PostAction {
        let ctx = app.action_context();
        let ch = test_channels();
        handle_action(app, action, &ctx, &ch)
    }

    #[test]
    fn debug_inspector_scroll_stops_at_the_last_line() {
        let mut app = test_app();
        app.open_debug_inspector("one\ntwo\nthree".into());
        for _ in 0..10 {
            act(&mut app, Action::DebugInspectorScrollDown);
        }
        assert_eq!(app.debug_inspector().unwrap().scroll, 2);
        act(&mut app, Action::DebugInspectorScrollUp);
        assert_eq!(app.debug_inspector().unwrap().scroll, 1);
    }

    #[test]
    fn backup_now_wakes_the_worker_once_while_pending() {
        let (wake_tx, wake_rx) = mpsc::channel();
        let ch = ActionChannels {
            backup_wake_tx: Box::leak(Box::new(wake_tx)),
            ..test_channels()
        };
        let mut app = app_with_issues();

        for _ in 0..2 {
            let ctx = app.action_context();
            handle_action(&mut app, Action::BackupNow, &ctx, &ch);
        }

        assert!(app.backup_manual_pending);
        assert_eq!(app.busy_count, 1);
        assert_eq!(wake_rx.try_iter().count(), 1);
    }

    #[test]
    fn backup_now_without_a_worker_says_so() {
        // `test_channels` drops the receivers, like a crashed worker.
        let mut app = app_with_issues();
        act(&mut app, Action::BackupNow);
        assert!(!app.backup_manual_pending);
        assert_eq!(app.busy_count, 0);
        assert_eq!(
            app.message(),
            Some((crate::backup::schedule::WORKER_STOPPED, MessageKind::Error))
        );
    }

    #[test]
    fn move_down_increments_row() {
        let mut app = app_with_issues();
        assert_eq!(app.project().cursor.rows[0], 0);
        act(&mut app, Action::MoveDown);
        assert_eq!(app.project().cursor.rows[0], 1);
    }

    #[test]
    fn move_up_decrements_row() {
        let mut app = app_with_issues();
        app.project_mut().cursor.rows[0] = 1;
        act(&mut app, Action::MoveUp);
        assert_eq!(app.project().cursor.rows[0], 0);
    }

    #[test]
    fn jump_column_right() {
        let mut app = app_with_issues();
        assert_eq!(app.project().cursor.column, Column::Todo);
        act(&mut app, Action::JumpColumnRight);
        // Should jump to InProgress (next column with issues)
        assert_eq!(app.project().cursor.column, Column::InProgress);
    }

    #[test]
    fn scroll_to_top() {
        let mut app = app_with_issues();
        app.project_mut().cursor.rows[0] = 1;
        act(&mut app, Action::ScrollToTop);
        assert_eq!(app.project().cursor.rows[0], 0);
    }

    #[test]
    fn scroll_to_bottom() {
        let mut app = app_with_issues();
        act(&mut app, Action::ScrollToBottom);
        assert_eq!(app.project().cursor.rows[0], 1); // 2 issues in Todo, last index is 1
    }

    // ================================================================
    // Normal mode: issue movement
    // ================================================================

    #[test]
    fn move_issue_right_changes_column() {
        let mut app = app_with_issues();
        assert_eq!(app.project().issues[0].column, Column::Todo);
        act(&mut app, Action::MoveIssueRight);
        assert_eq!(app.project().issues[0].column, Column::InProgress);
        assert!(app.project().is_dirty());
    }

    #[test]
    fn move_issue_left_changes_column() {
        let mut app = app_with_issues();
        app.project_mut().cursor.column = Column::InProgress;
        assert_eq!(app.project().issues[2].column, Column::InProgress);
        act(&mut app, Action::MoveIssueLeft);
        assert_eq!(app.project().issues[2].column, Column::Todo);
        assert!(app.project().is_dirty());
    }

    #[test]
    fn move_to_done() {
        let mut app = app_with_issues();
        act(&mut app, Action::MoveToDone);
        assert_eq!(app.project().issues[0].column, Column::Done);
        assert!(app.project().issues[0].done_at.is_some());
        assert!(app.project().is_dirty());
    }

    #[test]
    fn move_to_todo() {
        let mut app = app_with_issues();
        app.project_mut().cursor.column = Column::InProgress;
        act(&mut app, Action::MoveToTodo);
        assert_eq!(app.project().issues[2].column, Column::Todo);
        assert!(app.project().is_dirty());
    }

    #[test]
    fn undo_reverts_last_move() {
        let mut app = app_with_issues();
        act(&mut app, Action::MoveIssueRight);
        assert_eq!(app.project().issues[0].column, Column::InProgress);
        assert!(app.message().unwrap().0.contains("u to undo"));

        app.project_mut().mark_saved();
        act(&mut app, Action::Undo);
        assert_eq!(app.project().issues[0].column, Column::Todo);
        assert!(app.project().is_dirty());
        assert!(app.undo.is_none());
    }

    #[test]
    fn undo_restores_original_done_at() {
        let mut app = app_with_issues();
        app.project_mut().issues[0].column = Column::Done;
        app.project_mut().issues[0].done_at = Some(1700000000);
        app.project_mut().cursor.column = Column::Done;

        act(&mut app, Action::MoveToTodo);
        assert_eq!(app.project().issues[0].done_at, None);
        act(&mut app, Action::Undo);
        assert_eq!(app.project().issues[0].column, Column::Done);
        assert_eq!(app.project().issues[0].done_at, Some(1700000000));
    }

    #[test]
    fn undo_after_repeated_moves_returns_to_start() {
        let mut app = app_with_issues();
        act(&mut app, Action::MoveToDone);
        app.project_mut().cursor.column = Column::Done;
        act(&mut app, Action::MoveIssueLeft);
        assert_eq!(app.project().issues[0].column, Column::CodeReview);

        act(&mut app, Action::Undo);
        assert_eq!(app.project().issues[0].column, Column::Todo);
    }

    #[test]
    fn undo_reverts_bulk_move_in_one_step() {
        let mut app = app_with_issues();
        app.project_mut().marked_issues.insert("bork-1".to_string());
        app.project_mut().marked_issues.insert("bork-3".to_string());
        act(&mut app, Action::MoveToDone);
        assert_eq!(app.project().issues[0].column, Column::Done);
        assert_eq!(app.project().issues[2].column, Column::Done);

        act(&mut app, Action::Undo);
        assert_eq!(app.project().issues[0].column, Column::Todo);
        assert_eq!(app.project().issues[2].column, Column::InProgress);
    }

    #[test]
    fn undo_skips_issues_changed_since() {
        let mut app = app_with_issues();
        app.project_mut().marked_issues.insert("bork-1".to_string());
        app.project_mut().marked_issues.insert("bork-2".to_string());
        act(&mut app, Action::MoveToDone);
        app.project_mut().issues[1].column = Column::CodeReview;

        act(&mut app, Action::Undo);
        assert_eq!(app.project().issues[0].column, Column::Todo);
        assert_eq!(app.project().issues[1].column, Column::CodeReview);
        assert!(app.message().unwrap().0.contains("1 skipped"));
    }

    #[test]
    fn undo_does_nothing_after_window() {
        let mut app = app_with_issues();
        act(&mut app, Action::MoveIssueRight);
        app.undo.as_mut().unwrap().created_at -= crate::undo::UNDO_WINDOW;

        act(&mut app, Action::Undo);
        assert_eq!(app.project().issues[0].column, Column::InProgress);
        assert_eq!(app.message().unwrap().1, MessageKind::Warning);
    }

    #[test]
    fn undo_with_nothing_recorded_warns() {
        let mut app = app_with_issues();
        act(&mut app, Action::Undo);
        assert_eq!(app.message().unwrap().0, "Nothing to undo");
    }

    // ================================================================
    // Normal mode: CRUD actions
    // ================================================================

    #[test]
    fn create_issue_opens_dialog() {
        let mut app = test_app();
        act(&mut app, Action::CreateIssue);
        assert_eq!(app.input_mode(), InputMode::Dialog);
        assert!(app.dialog().is_some());
    }

    #[test]
    fn a_new_issue_skips_an_id_the_cli_took_since_the_last_poll() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let mut app = app_with_issues();
        app.project_mut().config.project_root = root.to_path_buf();
        let project = app.project_mut();
        crate::config::save_state(&project.to_state(), root).unwrap();
        project.update_base_snapshot();

        let mut state = crate::config::load_state(root);
        state.issues.push(test_issue("bork-4", Column::Todo));
        crate::config::save_state(&state, root).unwrap();
        // Same-second writes can share an mtime, so mark the file as unseen.
        app.project_mut().last_state_mtime = Some(std::time::SystemTime::UNIX_EPOCH);

        act(&mut app, Action::CreateIssue);
        act(&mut app, Action::DialogChar('x'));
        act(&mut app, Action::DialogSubmit);

        assert_eq!(app.message().unwrap().0, "Created bork-5");
        let ids: Vec<_> = app.project().issues.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["bork-1", "bork-2", "bork-3", "bork-4", "bork-5"]);
    }

    #[test]
    fn edit_issue_opens_dialog() {
        let mut app = app_with_issues();
        act(&mut app, Action::EditIssue);
        assert_eq!(app.input_mode(), InputMode::Dialog);
        let dialog = app.dialog().unwrap();
        assert!(dialog.is_editing());
        assert_eq!(dialog.title_text(), "Test issue bork-1");
    }

    #[test]
    fn delete_issue_opens_confirm() {
        let mut app = app_with_issues();
        act(&mut app, Action::DeleteIssue);
        assert_eq!(app.input_mode(), InputMode::Confirm);
        assert!(app.confirm().is_some());
    }

    #[test]
    fn delete_confirm_waits_for_teardown_before_removing_issue() {
        let mut app = app_with_issues();
        let project_id = app.project().id();
        act(&mut app, Action::DeleteIssue);
        assert_eq!(app.input_mode(), InputMode::Confirm);
        act(&mut app, Action::ConfirmYes);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert_eq!(app.project().issues.len(), 3);

        assert!(delete_issue_from_app(&mut app, &project_id, "bork-1").is_some());
        assert_eq!(app.project().issues.len(), 2);
        assert_eq!(app.project().issues[0].id, "bork-2");
        assert_eq!(app.project().deleted_issues[0].issue.id, "bork-1");
        assert!(app.project().is_dirty());
    }

    /// bork-1 is an orchestrator with a Claude session, a PR and links to
    /// bork-2 and bork-3.
    fn app_with_linked_orchestrator() -> App {
        let mut app = app_with_issues();
        let issues = &mut app.project_mut().issues;
        issues[0].kind = IssueKind::Orchestrator;
        issues[0]
            .sessions
            .insert(AgentKind::Claude, "claude-session-1".into());
        issues[0].github_pr_links.push(LinkedGithubPr {
            number: 42,
            imported: false,
            import_source: None,
        });
        issues[0].linked_issues = vec!["bork-2".into(), "bork-3".into()];
        issues[1].linked_issues = vec!["bork-1".into()];
        issues[2].linked_issues = vec!["bork-1".into()];
        app
    }

    fn confirm_delete(app: &mut App, ids: &[&str]) {
        let project_id = app.project().id();
        let deletions = ids
            .iter()
            .map(|id| (project_id.clone(), id.to_string()))
            .collect();
        delete_issues_from_app(app, deletions, MessageKind::Info);
    }

    #[test]
    fn undo_after_delete_restores_issue_and_both_sides_of_links() {
        let mut app = app_with_linked_orchestrator();
        let original = app.project().issues[0].clone();
        confirm_delete(&mut app, &["bork-1"]);
        assert!(app.project().issues[1].linked_issues.is_empty());
        assert!(app
            .message()
            .is_some_and(|(text, _)| text.contains("u to undo")));

        act(&mut app, Action::Undo);

        let project = app.project();
        let restored = project.issues.iter().find(|i| i.id == "bork-1").unwrap();
        assert_eq!(restored, &original);
        assert!(project.deleted_issues.is_empty());
        for id in ["bork-2", "bork-3"] {
            let other = project.issues.iter().find(|i| i.id == id).unwrap();
            assert_eq!(other.linked_issues, vec!["bork-1".to_string()]);
        }
    }

    #[test]
    fn undo_reverts_bulk_delete_in_one_step() {
        let mut app = app_with_issues();
        confirm_delete(&mut app, &["bork-1", "bork-3"]);
        assert_eq!(app.project().issues.len(), 1);

        act(&mut app, Action::Undo);
        let mut ids: Vec<_> = app.project().issues.iter().map(|i| i.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["bork-1", "bork-2", "bork-3"]);
    }

    #[test]
    fn undo_delete_keeps_changes_made_since() {
        let mut app = app_with_linked_orchestrator();
        confirm_delete(&mut app, &["bork-1"]);
        app.project_mut().issues[0].title = "Renamed by an agent".into();

        act(&mut app, Action::Undo);
        let other = &app.project().issues[0];
        assert_eq!(other.title, "Renamed by an agent");
        assert_eq!(other.linked_issues, vec!["bork-1".to_string()]);
    }

    #[test]
    fn undo_delete_picks_up_a_cli_restore_from_before_the_next_poll() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let mut app = app_with_issues();
        app.project_mut().config.project_root = root.to_path_buf();
        confirm_delete(&mut app, &["bork-1"]);
        // The TUI flushes the delete.
        let project = app.project_mut();
        crate::config::save_state(&project.to_state(), root).unwrap();
        project.update_base_snapshot();

        // The CLI restores and edits the issue before the TUI polls again.
        crate::ops::restore_issue(root, "bork-1").unwrap();
        let mut state = crate::config::load_state(root);
        let restored = state.issues.iter_mut().find(|i| i.id == "bork-1").unwrap();
        restored.title = "Edited from the CLI".into();
        crate::config::save_state(&state, root).unwrap();
        // Same-second writes can share an mtime, so mark the file as unseen.
        app.project_mut().last_state_mtime = Some(std::time::SystemTime::UNIX_EPOCH);

        act(&mut app, Action::Undo);
        let restored: Vec<_> = app
            .project()
            .issues
            .iter()
            .filter(|i| i.id == "bork-1")
            .collect();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].title, "Edited from the CLI");
    }

    #[test]
    fn undo_delete_skips_an_issue_restored_since() {
        let mut app = app_with_issues();
        confirm_delete(&mut app, &["bork-1"]);
        // Restored by the CLI and picked up by the merge before the undo.
        let project = app.project_mut();
        crate::ops::restore_deleted(
            &mut project.issues,
            &mut project.deleted_issues,
            "bork-1",
            None,
        )
        .unwrap();
        project.issues.last_mut().unwrap().title = "Edited after restore".into();

        act(&mut app, Action::Undo);
        let restored: Vec<_> = app
            .project()
            .issues
            .iter()
            .filter(|i| i.id == "bork-1")
            .collect();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].title, "Edited after restore");
    }

    #[test]
    fn enter_cancels_a_delete_prompt() {
        let mut app = app_with_issues();
        act(&mut app, Action::DeleteIssue);
        act(&mut app, Action::ConfirmDefault);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert!(app.confirm().is_none());
        assert!(app.project().deleted_issues.is_empty());
    }

    #[test]
    fn enter_still_confirms_other_prompts() {
        let mut app = app_with_issues();
        act(&mut app, Action::ArchiveIssue);
        act(&mut app, Action::ConfirmDefault);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert!(app.confirm().is_none());
        assert!(app.busy_count > 0);
    }

    #[test]
    fn delete_prompt_names_the_issue_and_its_links() {
        let mut app = app_with_linked_orchestrator();
        act(&mut app, Action::DeleteIssue);
        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("Delete bork-1: Test issue bork-1 (orchestrator, 2 linked)? y to delete, n to cancel")
        );
    }

    #[test]
    fn bulk_delete_prompt_counts_issues_with_links() {
        let mut app = app_with_linked_orchestrator();
        app.project_mut().marked_issues.insert("bork-1".into());
        app.project_mut().marked_issues.insert("bork-2".into());
        act(&mut app, Action::DeleteIssue);
        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("Delete 2 issues (2 with links)? y to delete, n to cancel")
        );
    }

    #[test]
    fn delete_confirm_no_cancels() {
        let mut app = app_with_issues();
        act(&mut app, Action::DeleteIssue);
        act(&mut app, Action::ConfirmNo);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert_eq!(app.project().issues.len(), 3);
    }

    #[test]
    fn archive_issue_opens_confirm_with_archive_action() {
        let mut app = app_with_issues();
        act(&mut app, Action::ArchiveIssue);
        assert_eq!(app.input_mode(), InputMode::Confirm);
        match app.pending_confirm().unwrap() {
            ConfirmAction::ArchiveIssue { issue_ids, .. } => assert_eq!(issue_ids, &["bork-1"]),
            _ => panic!("expected ArchiveIssue"),
        }
    }

    #[test]
    fn archive_issue_in_app_moves_to_done_and_drops_worktree() {
        let mut app = app_with_issues();
        let project_id = app.project().id();
        app.project_mut().issues[0].worktree = Some("bork-1-slug".to_string());

        assert!(archive_issue_in_app(&mut app, &project_id, "bork-1"));

        let issue = &app.project().issues[0];
        assert_eq!(issue.column, Column::Done);
        assert!(issue.done_at.is_some());
        assert!(issue.worktree.is_none());
        assert!(app.project().is_dirty());
    }

    #[test]
    fn an_archived_worktree_is_not_reassigned_from_the_stale_poll_cache() {
        let mut app = app_with_issues();
        let project_id = app.project().id();
        app.project_mut().issues[0].worktree = Some("bork-1-slug".to_string());
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1-slug".into(), "bork-1/slug".into());

        assert!(archive_issue_in_app(&mut app, &project_id, "bork-1"));
        app.project_mut().auto_assign_worktrees();

        assert!(app.project().issues[0].worktree.is_none());
    }

    /// A project root with a real `main/` checkout and one worktree,
    /// `bork-1-slug`, holding an uncommitted file, plus the issue that owns
    /// it. The project name is unique, so the archive's session kill can't
    /// hit a real session.
    fn project_with_dirty_worktree() -> (tempfile::TempDir, AppConfig, Issue) {
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .args(args)
                .current_dir(&main)
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?}: {status:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&[
            "worktree",
            "add",
            "-q",
            "../bork-1-slug",
            "-b",
            "bork-1/slug",
        ]);
        std::fs::write(root.path().join("bork-1-slug/dirty.txt"), "uncommitted").unwrap();

        let mut config = test_config();
        config.project_root = root.path().to_path_buf();
        config.project_name = format!("bork-force-archive-test-{}", std::process::id());
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.worktree = Some("bork-1-slug".into());
        (root, config, issue)
    }

    #[test]
    fn archiving_a_dirty_worktree_offers_to_force_it() {
        let (root, config, issue) = project_with_dirty_worktree();
        let project_id = root.path().to_path_buf();

        let result = archive_issue_off_thread(&config, &project_id, &issue, Removal::Safe);

        assert!(result.issues_to_archive.is_empty());
        assert_eq!(result.force_archive_offers.len(), 1);
        let (offer_project, offer_issue, reason) = &result.force_archive_offers[0];
        assert_eq!(offer_project, &project_id);
        assert_eq!(offer_issue, "bork-1");
        assert!(matches!(reason, ForceRequired::Uncommitted(_)));
        assert!(root.path().join("bork-1-slug").exists());
    }

    #[test]
    fn a_forced_archive_discards_the_uncommitted_changes() {
        let (root, config, issue) = project_with_dirty_worktree();
        let project_id = root.path().to_path_buf();

        let result =
            archive_issue_off_thread(&config, &project_id, &issue, Removal::ForceSkipTeardown);

        assert_eq!(
            result.issues_to_archive,
            vec![(project_id, "bork-1".to_string())]
        );
        assert!(result.force_archive_offers.is_empty());
        assert!(!root.path().join("bork-1-slug").exists());
    }

    #[test]
    fn a_forced_archive_warns_about_a_teardown_it_went_past() {
        let (root, mut config, issue) = project_with_dirty_worktree();
        config.teardown_script = Some("exit 3".into());
        let project_id = root.path().to_path_buf();

        let result = archive_issue_off_thread(&config, &project_id, &issue, Removal::Force);

        assert_eq!(result.message_kind, MessageKind::Warning);
        assert!(
            result
                .message
                .ends_with(", but its teardown script failed (exit 3)"),
            "{}",
            result.message
        );
        assert_eq!(
            result.issues_to_archive,
            vec![(project_id, "bork-1".to_string())]
        );
        assert!(!root.path().join("bork-1-slug").exists());
    }

    fn offer(app: &mut App, offers: Vec<(ProjectId, String, ForceRequired)>) -> bool {
        queue_force_archive(app, offers);
        show_queued_force_archive(app)
    }

    fn dirty(project_id: &ProjectId, issue_id: &str) -> (ProjectId, String, ForceRequired) {
        (
            project_id.clone(),
            issue_id.into(),
            ForceRequired::Uncommitted("fatal: dirty".into()),
        )
    }

    fn teardown_failed(
        project_id: &ProjectId,
        issue_id: &str,
        dirty: bool,
    ) -> (ProjectId, String, ForceRequired) {
        (
            project_id.clone(),
            issue_id.into(),
            ForceRequired::TeardownFailed { code: 2, dirty },
        )
    }

    fn plan_not_saved(
        project_id: &ProjectId,
        issue_id: &str,
        dirty: bool,
    ) -> (ProjectId, String, ForceRequired) {
        (
            project_id.clone(),
            issue_id.into(),
            ForceRequired::PlanNotSaved {
                error: "disk full".into(),
                dirty,
            },
        )
    }

    #[test]
    fn an_unsaved_plan_asks_before_archiving_and_runs_the_teardown_when_forced() {
        let mut app = app_with_issues();
        let project_id = app.project().id();

        assert!(offer(
            &mut app,
            vec![plan_not_saved(&project_id, "bork-1", false)]
        ));

        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("bork-1's plan couldn't be saved (disk full). Archive anyway and lose the plan? (y/n)")
        );
        match app.pending_confirm() {
            Some(ConfirmAction::ArchiveIssue {
                attempt: ArchiveAttempt::Forced { teardown_due },
                ..
            }) => assert_eq!(teardown_due, &["bork-1"]),
            other => panic!("expected a forced ArchiveIssue, got {other:?}"),
        }
    }

    #[test]
    fn an_unsaved_plan_names_every_other_problem() {
        let mut app = app_with_issues();
        let project_id = app.project().id();

        assert!(offer(
            &mut app,
            vec![plan_not_saved(&project_id, "bork-1", true)]
        ));
        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("bork-1's plan couldn't be saved (disk full) and its worktree has uncommitted changes. Archive anyway, losing the plan and the changes? (y/n)")
        );
        app.close_overlay();

        assert!(offer(
            &mut app,
            vec![
                plan_not_saved(&project_id, "bork-1", false),
                teardown_failed(&project_id, "bork-2", false),
            ]
        ));
        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("2 issues stopped short (bork-1: plan not saved, bork-2: teardown exit 2). Archive anyway and lose the unsaved plans? (y/n)")
        );
        match app.pending_confirm() {
            Some(ConfirmAction::ArchiveIssue {
                attempt: ArchiveAttempt::Forced { teardown_due },
                ..
            }) => {
                assert_eq!(teardown_due, &["bork-1"])
            }
            other => panic!("expected a forced ArchiveIssue, got {other:?}"),
        }
    }

    #[test]
    fn a_forced_archive_runs_the_teardown_only_where_it_is_due() {
        let forced = ArchiveAttempt::Forced {
            teardown_due: vec!["bork-1".to_string()],
        };
        assert_eq!(
            archive_removal(&ArchiveAttempt::First, "bork-1"),
            Removal::Safe
        );
        assert_eq!(archive_removal(&forced, "bork-1"), Removal::Force);
        assert_eq!(
            archive_removal(&forced, "bork-2"),
            Removal::ForceSkipTeardown
        );
    }

    #[test]
    fn combined_results_keep_warnings() {
        let warning = |message: &str| ActionResult {
            message: message.into(),
            message_kind: MessageKind::Warning,
            ..Default::default()
        };
        let combined = combine_results(
            vec![
                warning("Deleted bork-1 but couldn't remove its saved plans: denied"),
                ActionResult::default(),
            ],
            "Deleted 2 issues".into(),
        );
        assert_eq!(combined.message_kind, MessageKind::Warning);
        assert_eq!(
            combined.message,
            "Deleted 2 issues; Deleted bork-1 but couldn't remove its saved plans: denied"
        );
    }

    #[test]
    fn a_prune_that_kept_unsaved_plans_asks_to_remove_them() {
        use crate::prune::PruneTarget;
        let mut app = app_with_issues();
        let project_id = app.project().id();
        let target = |worktree: &str, issue_id: &str| PruneTarget {
            worktree: worktree.into(),
            issue_id: Some(issue_id.into()),
        };

        queue_force_prune(&mut app, project_id.clone(), Vec::new());
        assert!(!show_queued_force_prune(&mut app));

        queue_force_prune(
            &mut app,
            project_id.clone(),
            vec![target("bork-1-a", "bork-1")],
        );
        assert!(show_queued_force_prune(&mut app));
        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("Kept bork-1-a: its plan couldn't be saved. Remove it anyway and lose the plan? (y/n)")
        );
        match app.pending_confirm() {
            Some(ConfirmAction::ForcePrune { targets, .. }) => {
                assert_eq!(targets, &vec![target("bork-1-a", "bork-1")])
            }
            other => panic!("expected ForcePrune, got {other:?}"),
        }
        app.close_overlay();

        queue_force_prune(
            &mut app,
            project_id,
            vec![target("bork-1-a", "bork-1"), target("bork-2-b", "bork-2")],
        );
        assert!(show_queued_force_prune(&mut app));
        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("Kept 2 worktrees whose plan couldn't be saved (bork-1-a, bork-2-b). Remove them anyway and lose the plans? (y/n)")
        );
    }

    #[test]
    fn a_force_offer_asks_before_discarding_anything() {
        let mut app = app_with_issues();
        let project_id = app.project().id();

        assert!(offer(&mut app, vec![dirty(&project_id, "bork-1")]));

        assert_eq!(app.input_mode(), InputMode::Confirm);
        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some(
                "bork-1's worktree has uncommitted changes. Archive anyway and discard them? (y/n)"
            )
        );
        match app.pending_confirm() {
            Some(ConfirmAction::ArchiveIssue {
                issue_ids,
                project_id: confirmed_project,
                attempt: ArchiveAttempt::Forced { teardown_due },
            }) => {
                assert_eq!(issue_ids, &["bork-1"]);
                assert_eq!(confirmed_project, &project_id);
                assert!(teardown_due.is_empty());
            }
            _ => panic!("expected a forced ArchiveIssue"),
        }
        assert!(app.queued_force_archives.is_empty());
    }

    #[test]
    fn a_force_offer_names_a_failing_teardown() {
        let mut app = app_with_issues();
        let project_id = app.project().id();

        offer(
            &mut app,
            vec![teardown_failed(&project_id, "bork-1", false)],
        );

        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("bork-1's teardown script failed (exit 2). Archive anyway? (y/n)")
        );
    }

    #[test]
    fn a_failing_teardown_on_a_dirty_worktree_warns_about_the_changes() {
        let mut app = app_with_issues();
        let project_id = app.project().id();

        offer(&mut app, vec![teardown_failed(&project_id, "bork-1", true)]);

        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("bork-1's teardown script failed (exit 2) and its worktree has uncommitted changes. Archive anyway and discard them? (y/n)")
        );
    }

    #[test]
    fn several_force_offers_become_one_prompt_naming_each_card() {
        let mut app = app_with_issues();
        let project_id = app.project().id();

        offer(
            &mut app,
            vec![
                dirty(&project_id, "bork-1"),
                teardown_failed(&project_id, "bork-2", false),
            ],
        );

        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("2 issues stopped short (bork-1: uncommitted changes, bork-2: teardown exit 2). Archive anyway and discard their uncommitted changes? (y/n)")
        );
        match app.pending_confirm() {
            Some(ConfirmAction::ArchiveIssue {
                issue_ids,
                attempt: ArchiveAttempt::Forced { .. },
                ..
            }) => assert_eq!(issue_ids, &["bork-1", "bork-2"]),
            _ => panic!("expected a forced ArchiveIssue"),
        }
    }

    #[test]
    fn a_combined_prompt_without_dirty_worktrees_does_not_mention_discarding() {
        let mut app = app_with_issues();
        let project_id = app.project().id();

        offer(
            &mut app,
            ["bork-1", "bork-2", "bork-3", "bork-4", "bork-5"]
                .into_iter()
                .map(|id| teardown_failed(&project_id, id, false))
                .collect(),
        );

        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("5 issues stopped short (bork-1: teardown exit 2, bork-2: teardown exit 2, bork-3: teardown exit 2, 2 more). Archive anyway? (y/n)")
        );
    }

    #[test]
    fn a_force_offer_waits_until_the_board_is_back_in_normal_mode() {
        let mut app = app_with_issues();
        let project_id = app.project().id();
        app.start_search();

        assert!(!offer(&mut app, vec![dirty(&project_id, "bork-1")]));
        assert_eq!(app.input_mode(), InputMode::Search);
        assert!(app.confirm().is_none());

        app.close_overlay();
        assert!(show_queued_force_archive(&mut app));
        assert!(matches!(
            app.pending_confirm(),
            Some(ConfirmAction::ArchiveIssue {
                attempt: ArchiveAttempt::Forced { .. },
                ..
            })
        ));
    }

    #[test]
    fn a_force_offer_leaves_an_open_prompt_alone_and_queues_behind_it() {
        let mut app = app_with_issues();
        let project_id = app.project().id();
        offer(&mut app, vec![dirty(&project_id, "bork-1")]);

        assert!(!offer(&mut app, vec![dirty(&project_id, "bork-2")]));
        match app.pending_confirm() {
            Some(ConfirmAction::ArchiveIssue { issue_ids, .. }) => {
                assert_eq!(issue_ids, &["bork-1"])
            }
            _ => panic!("expected the first offer to stay open"),
        }

        app.close_overlay();
        assert!(show_queued_force_archive(&mut app));
        match app.pending_confirm() {
            Some(ConfirmAction::ArchiveIssue { issue_ids, .. }) => {
                assert_eq!(issue_ids, &["bork-2"])
            }
            _ => panic!("expected the queued offer"),
        }
    }

    #[test]
    fn a_repeated_offer_for_a_card_replaces_the_queued_one() {
        let mut app = app_with_issues();
        let project_id = app.project().id();
        app.start_search();

        queue_force_archive(&mut app, vec![dirty(&project_id, "bork-1")]);
        queue_force_archive(
            &mut app,
            vec![teardown_failed(&project_id, "bork-1", false)],
        );

        assert_eq!(
            app.queued_force_archives,
            vec![teardown_failed(&project_id, "bork-1", false)]
        );
    }

    #[test]
    fn combined_results_keep_every_force_offer() {
        let project_id = PathBuf::from("/tmp/test-bork");
        let offer = |id: &str| ActionResult {
            message: format!("{id} is dirty"),
            message_kind: MessageKind::Error,
            force_archive_offers: vec![(
                project_id.clone(),
                id.to_string(),
                ForceRequired::Uncommitted("fatal: dirty".into()),
            )],
            ..Default::default()
        };

        let combined = combine_results(vec![offer("bork-1"), offer("bork-2")], "done".into());

        assert_eq!(combined.force_archive_offers.len(), 2);
    }

    #[test]
    fn archive_issue_in_app_unknown_id_is_noop() {
        let mut app = app_with_issues();
        let project_id = app.project().id();
        assert!(!archive_issue_in_app(&mut app, &project_id, "bork-99"));
    }

    #[test]
    fn dialog_create_in_done_column_stamps_done_at() {
        let mut app = test_app();
        let ctx = app.action_context();
        app.open_dialog_in_column(Column::Done, &ctx);
        if let Some(dialog) = app.dialog_mut() {
            dialog.title.insert_str("Born done");
        }
        submit_dialog(&mut app, &ctx, test_channels().action_tx);

        let issue = app.project().issues.last().unwrap();
        assert_eq!(issue.column, Column::Done);
        assert!(
            issue.done_at.is_some(),
            "TUI create in Done must stamp done_at like the CLI"
        );
    }

    // ================================================================
    // Normal mode: misc actions
    // ================================================================

    #[test]
    fn quit_asks_before_quitting() {
        let mut app = test_app();
        act(&mut app, Action::Quit);
        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("Quit bork? Agent sessions keep running (y/n)")
        );
        assert!(!app.should_quit);
    }

    #[test]
    fn quit_quits_once_confirmed() {
        let mut app = test_app();
        act(&mut app, Action::Quit);
        act(&mut app, Action::ConfirmYes);
        assert!(app.should_quit);
    }

    #[test]
    fn quit_keeps_the_board_open_when_declined() {
        let mut app = test_app();
        act(&mut app, Action::Quit);
        act(&mut app, Action::ConfirmNo);
        assert!(!app.should_quit);
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    #[test]
    fn close_window_asks_before_closing() {
        let mut app = test_app();
        act(&mut app, Action::CloseWindow);
        assert_eq!(app.input_mode(), InputMode::Confirm);
        assert_eq!(
            app.confirm().map(|confirm| confirm.message.as_str()),
            Some("Close the bork window? (y/n)")
        );
        assert!(!app.close_window_requested);
        assert!(!app.should_quit);
    }

    #[test]
    fn close_window_closes_once_confirmed() {
        let mut app = test_app();
        act(&mut app, Action::CloseWindow);
        act(&mut app, Action::ConfirmYes);
        assert!(app.close_window_requested);
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    #[test]
    fn close_window_stays_open_when_declined() {
        let mut app = test_app();
        act(&mut app, Action::CloseWindow);
        act(&mut app, Action::ConfirmNo);
        assert!(!app.close_window_requested);
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    #[test]
    fn search_start_enters_search_mode() {
        let mut app = test_app();
        act(&mut app, Action::SearchStart);
        assert_eq!(app.input_mode(), InputMode::Search);
    }

    #[test]
    fn show_help_enters_help_mode() {
        let mut app = test_app();
        act(&mut app, Action::ShowHelp);
        assert_eq!(app.input_mode(), InputMode::Help);
    }

    #[test]
    fn close_help_returns_to_normal() {
        let mut app = test_app();
        act(&mut app, Action::ShowHelp);
        assert_eq!(app.input_mode(), InputMode::Help);
        act(&mut app, Action::CloseHelp);
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    #[test]
    fn sync_prs_returns_none() {
        let mut app = test_app();
        let post = act(&mut app, Action::SyncPRs);
        assert!(matches!(post, PostAction::None));
    }

    #[test]
    fn add_issue_opens_dialog_for_current_column() {
        let mut app = app_with_issues();
        app.project_mut().cursor.column = Column::InProgress; // InProgress
        act(&mut app, Action::AddIssue);
        assert_eq!(app.input_mode(), InputMode::Dialog);
        let dialog = app.dialog().unwrap();
        assert_eq!(dialog.target_column, Some(Column::InProgress));
    }

    #[test]
    fn noop_does_nothing() {
        let mut app = test_app();
        let post = act(&mut app, Action::Noop);
        assert!(matches!(post, PostAction::None));
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    // ================================================================
    // Search mode dispatch
    // ================================================================

    #[test]
    fn search_char_appends() {
        let mut app = test_app();
        act(&mut app, Action::SearchStart);
        act(&mut app, Action::SearchChar('a'));
        act(&mut app, Action::SearchChar('b'));
        assert_eq!(app.search_query(), "ab");
    }

    #[test]
    fn search_backspace_removes() {
        let mut app = test_app();
        act(&mut app, Action::SearchStart);
        act(&mut app, Action::SearchChar('a'));
        act(&mut app, Action::SearchChar('b'));
        act(&mut app, Action::SearchBackspace);
        assert_eq!(app.search_query(), "a");
    }

    #[test]
    fn search_confirm_returns_to_normal() {
        let mut app = test_app();
        act(&mut app, Action::SearchStart);
        act(&mut app, Action::SearchChar('x'));
        act(&mut app, Action::SearchConfirm);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert_eq!(app.search_query(), "x"); // query preserved
    }

    #[test]
    fn search_cancel_clears_and_returns() {
        let mut app = test_app();
        act(&mut app, Action::SearchStart);
        act(&mut app, Action::SearchChar('x'));
        act(&mut app, Action::SearchCancel);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert_eq!(app.search_query(), ""); // query cleared
    }

    // ================================================================
    // Kill session (confirm flow, no actual tmux)
    // ================================================================

    #[test]
    fn kill_session_no_active_session_shows_message() {
        let mut app = app_with_issues();
        act(&mut app, Action::KillSession);
        // No active session, so it just sets a message
        assert_eq!(app.input_mode(), InputMode::Normal);
        let (msg, kind) = app.message().unwrap();
        assert!(msg.contains("No active session"));
        assert_eq!(kind, MessageKind::Warning);
    }

    #[test]
    fn kill_session_with_active_session_opens_confirm() {
        let mut app = app_with_issues();
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-1".to_string());
        act(&mut app, Action::KillSession);
        assert_eq!(app.input_mode(), InputMode::Confirm);
    }

    // ================================================================
    // Warning messages for missing prerequisites
    // ================================================================

    #[test]
    fn open_pr_no_pr_shows_warning() {
        let mut app = app_with_issues();
        act(&mut app, Action::OpenPR);
        let (msg, kind) = app.message().unwrap();
        assert!(msg.contains("No PR found"));
        assert_eq!(kind, MessageKind::Warning);
    }

    #[test]
    fn open_pr_with_several_linked_prs_opens_the_picker() {
        let mut app = app_with_issues();
        for number in [41, 42] {
            app.project_mut().issues[0]
                .github_pr_links
                .push(LinkedGithubPr {
                    number,
                    imported: false,
                    import_source: None,
                });
        }
        act(&mut app, Action::OpenPR);
        assert_eq!(app.input_mode(), InputMode::StackDetails);
        let details = app.stack_details().unwrap();
        assert_eq!(details.issue_id, "bork-1");
        assert_eq!(details.selected, 0);
    }

    #[test]
    fn open_pr_on_a_stack_that_is_still_loading_opens_the_picker() {
        let mut app = stack_test_app(0);
        app.project_mut().live.github_stacks.clear();
        app.project_mut().live.stacks_available = false;
        app.project_mut().issues.push(Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::Todo)
        });
        act(&mut app, Action::OpenPR);
        assert_eq!(app.input_mode(), InputMode::StackDetails);
    }

    #[test]
    fn open_all_prs_no_pr_shows_warning() {
        let mut app = app_with_issues();
        act(&mut app, Action::OpenAllPRs);
        let (msg, kind) = app.message().unwrap();
        assert!(msg.contains("No PR found"));
        assert_eq!(kind, MessageKind::Warning);
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    #[test]
    fn open_linear_without_any_known_url_says_which_link() {
        let mut app = app_with_issues();
        app.project_mut().issues[0]
            .linear_links
            .push(crate::types::LinkedLinear::bare("VIL-9"));
        act(&mut app, Action::OpenLinear);
        let (msg, kind) = app.message().unwrap();
        assert!(msg.contains("No Linear URL known for VIL-9"), "{msg}");
        assert_eq!(kind, MessageKind::Warning);
    }

    #[test]
    fn open_linear_no_url_shows_warning() {
        let mut app = app_with_issues();
        act(&mut app, Action::OpenLinear);
        let (msg, kind) = app.message().unwrap();
        assert!(msg.contains("No Linear issue linked"));
        assert_eq!(kind, MessageKind::Warning);
    }

    // ================================================================
    // summarize_open_links: batch-open outcome summaries
    // ================================================================

    #[test]
    fn open_links_single_success_names_the_link() {
        let result = summarize_open_links("PR", 1, "#42", vec![]);
        assert_eq!(result.message, "Opened PR #42");
        assert_eq!(result.message_kind, MessageKind::Info);
    }

    #[test]
    fn open_links_multi_success_reports_count() {
        let result = summarize_open_links("PR", 3, "#1", vec![]);
        assert_eq!(result.message, "Opened 3 PRs");
        assert_eq!(result.message_kind, MessageKind::Info);
    }

    #[test]
    fn open_links_single_failure_includes_label_and_error() {
        let result = summarize_open_links("PR", 1, "#42", vec!["#42: no handler".to_string()]);
        assert_eq!(result.message, "Failed to open PR #42: no handler");
        assert_eq!(result.message_kind, MessageKind::Error);
    }

    #[test]
    fn open_links_partial_failure_reports_opened_count() {
        let result = summarize_open_links("PR", 3, "#1", vec!["#2: gone".to_string()]);
        assert_eq!(result.message, "Opened 2 of 3 PRs; #2: gone");
        assert_eq!(result.message_kind, MessageKind::Error);
    }

    #[test]
    fn open_links_extra_failures_are_counted() {
        let failures = vec!["BORK-1: no handler".to_string(), "BORK-2: gone".to_string()];
        let result = summarize_open_links("Linear issue", 2, "BORK-1", failures);
        assert_eq!(
            result.message,
            "Failed to open Linear issue BORK-1: no handler (+1 more failed)"
        );
        assert_eq!(result.message_kind, MessageKind::Error);
    }

    #[test]
    fn debug_inspect_no_issue_shows_warning() {
        let mut app = test_app();
        app.project_mut().config.debug = true;
        act(&mut app, Action::DebugInspect);
        let (msg, kind) = app.message().unwrap();
        assert!(msg.contains("No issue selected"));
        assert_eq!(kind, MessageKind::Warning);
    }

    #[test]
    fn submit_empty_title_shows_warning() {
        let mut app = test_app();
        let ctx = app.action_context();
        app.open_dialog(&ctx);
        // Title is empty by default, submit immediately
        act(&mut app, Action::DialogSubmit);
        assert_eq!(app.input_mode(), InputMode::Normal);
        let (msg, kind) = app.message().unwrap();
        assert!(msg.contains("Title cannot be empty"));
        assert_eq!(kind, MessageKind::Warning);
    }

    // --- Multi-project / sidebar tests ---

    fn test_multi_app() -> App {
        let mut app = App::new(
            test_config_named("alpha"),
            crate::config::AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![test_issue("alpha-1", Column::Todo)],
            },
        );
        app.add_background_project(
            test_config_named("beta"),
            crate::config::AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![test_issue("beta-1", Column::InProgress)],
            },
        );
        app.add_background_project(
            test_config_named("gamma"),
            crate::config::AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![test_issue("gamma-1", Column::Todo)],
            },
        );
        app.enable_sidebar();
        app
    }

    #[test]
    fn sidebar_toggle_opens_and_closes() {
        let mut app = test_multi_app();
        assert_eq!(app.input_mode(), InputMode::Normal);

        let post = handle_sidebar(&mut app, Action::ToggleSidebar);
        assert!(matches!(post, PostAction::None));
    }

    #[test]
    fn sidebar_toggle_opens_immediately_and_dispatches_reload() {
        crate::global_config::tests::with_temp_config("sidebar-reload", || {
            let mut app = test_multi_app();
            assert_eq!(app.input_mode(), InputMode::Normal);
            assert!(!app.sidebar_open());

            let (reload_tx, reload_rx) = mpsc::channel();
            let ctx = app.action_context();
            let ch = ActionChannels {
                action_tx: Box::leak(Box::new(mpsc::channel().0)),
                pr_wake_tx: Box::leak(Box::new(mpsc::channel().0)),
                linear_wake_tx: Box::leak(Box::new(mpsc::channel().0)),
                backup_wake_tx: Box::leak(Box::new(mpsc::channel().0)),
                git_wake_tx: Box::leak(Box::new(mpsc::channel().0)),
                reload_tx: &reload_tx,
            };
            handle_action(&mut app, Action::ToggleSidebar, &ctx, &ch);

            assert_eq!(app.input_mode(), InputMode::Sidebar);
            assert!(app.sidebar_open());

            // Background thread should send a ReloadResult
            let result = reload_rx.recv_timeout(std::time::Duration::from_secs(5));
            assert!(result.is_ok());
        });
    }

    #[test]
    fn sidebar_navigation_wraps_around() {
        let mut app = test_multi_app();
        open_sidebar(&mut app, 0);

        handle_sidebar(&mut app, Action::SidebarUp);
        assert_eq!(app.sidebar.as_ref().unwrap().selected, 2);

        handle_sidebar(&mut app, Action::SidebarDown);
        assert_eq!(app.sidebar.as_ref().unwrap().selected, 0);

        handle_sidebar(&mut app, Action::SidebarDown);
        assert_eq!(app.sidebar.as_ref().unwrap().selected, 1);

        handle_sidebar(&mut app, Action::SidebarDown);
        assert_eq!(app.sidebar.as_ref().unwrap().selected, 2);

        handle_sidebar(&mut app, Action::SidebarDown);
        assert_eq!(app.sidebar.as_ref().unwrap().selected, 0);
    }

    #[test]
    fn sidebar_select_returns_switch_project() {
        let mut app = test_multi_app();
        app.sidebar.as_mut().unwrap().selected = 1;

        let post = handle_sidebar(&mut app, Action::SidebarSelect);
        assert!(matches!(post, PostAction::SwitchProject { .. }));
        if let PostAction::SwitchProject { id } = &post {
            assert_eq!(*id, app.projects[1].id());
        }
        assert_eq!(
            app.sidebar.as_ref().unwrap().swimlanes,
            vec![app.projects[1].id()]
        );
    }

    #[test]
    fn sidebar_select_same_project_no_switch() {
        let mut app = test_multi_app();
        app.sidebar.as_mut().unwrap().selected = 0;

        let post = handle_sidebar(&mut app, Action::SidebarSelect);
        assert!(matches!(post, PostAction::None));
    }

    fn register_test_projects(app: &App) {
        for project in &app.projects {
            crate::global_config::register_project(
                &project.config.project_name,
                &project.config.project_root,
            )
            .unwrap();
        }
    }

    /// Send a key the way the event loop does: through the key map of
    /// whatever is open.
    fn press(app: &mut App, code: crossterm::event::KeyCode) -> PostAction {
        let key = crossterm::event::KeyEvent::from(code);
        let dialog_field = app.dialog().map(|dialog| dialog.current_field());
        let action = crate::input::map_key_to_action(key, app.input_mode(), dialog_field);
        act(app, action)
    }

    fn screen(app: &App) -> String {
        crate::ui::test_screen(100, 30, |frame| crate::ui::render(frame, app)).join("\n")
    }

    #[test]
    fn closing_help_opened_from_the_sidebar_gives_the_keys_back_to_the_sidebar() {
        use crossterm::event::KeyCode;

        let mut app = test_multi_app();
        open_sidebar(&mut app, 0);
        let board_cursor = app.project().cursor;

        press(&mut app, KeyCode::Char('?'));
        assert!(screen(&app).contains("Keybindings"));
        press(&mut app, KeyCode::Esc);

        let after_help = screen(&app);
        assert!(!after_help.contains("Keybindings"));
        assert!(after_help.contains(" Projects "), "{after_help}");
        assert!(after_help.contains("swimlane"), "{after_help}");

        // The sidebar is still on screen, so `j` has to move its selection,
        // not the board's.
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.sidebar.as_ref().unwrap().selected, 1);
        assert_eq!(app.project().cursor, board_cursor);

        press(&mut app, KeyCode::Esc);
        assert!(!screen(&app).contains(" Projects "));
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    #[test]
    fn a_prompt_opened_from_the_sidebar_goes_back_to_it_on_no() {
        use crossterm::event::KeyCode;

        let mut app = test_multi_app();
        open_sidebar(&mut app, 1);

        press(&mut app, KeyCode::Char('D'));
        assert!(app.pending_confirm().is_some());
        assert!(screen(&app).contains(" Projects "));
        press(&mut app, KeyCode::Char('n'));

        assert_eq!(app.input_mode(), InputMode::Sidebar);
        assert!(screen(&app).contains(" Projects "));
    }

    #[test]
    fn closing_everything_drops_the_dialog_under_an_attach_picker() {
        let mut app = test_app();
        app.tools.linear = true;
        app.project_mut().live.linear_issues = vec![test_linear_issue("uuid-1", "TEST-1", "First")];
        let ctx = app.action_context();
        app.open_dialog(&ctx);
        app.open_attach_picker(ImportSource::Linear, &ctx);
        assert_eq!(app.input_mode(), InputMode::LinearPicker);
        assert!(app.dialog().is_some());

        // Closing the picker hands the dialog back.
        app.close_overlay();
        assert_eq!(app.input_mode(), InputMode::Dialog);

        app.open_attach_picker(ImportSource::Linear, &ctx);
        app.close_overlays();
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert!(app.dialog().is_none());
        assert!(app.import_picker().is_none());
    }

    fn open_sidebar(app: &mut App, selected: usize) {
        app.open_sidebar();
        app.sidebar.as_mut().unwrap().selected = selected;
    }

    #[test]
    fn sidebar_move_persists_order() {
        crate::global_config::tests::with_temp_config("sidebar-move", || {
            let mut app = test_multi_app();
            register_test_projects(&app);
            open_sidebar(&mut app, 2);

            handle_sidebar(&mut app, Action::SidebarMoveUp);

            let names: Vec<String> = crate::global_config::list_projects()
                .into_iter()
                .map(|entry| entry.name)
                .collect();
            assert_eq!(names, ["alpha", "gamma", "beta"]);
            assert_eq!(app.sidebar.as_ref().unwrap().selected, 1);
        });
    }

    #[test]
    fn sidebar_move_at_edge_saves_nothing() {
        crate::global_config::tests::with_temp_config("sidebar-move-edge", || {
            let mut app = test_multi_app();
            open_sidebar(&mut app, 0);

            handle_sidebar(&mut app, Action::SidebarMoveUp);

            assert!(crate::global_config::list_projects().is_empty());
            assert_eq!(app.sidebar.as_ref().unwrap().selected, 0);
            assert!(app.message().is_none());
        });
    }

    fn rename_buffer(app: &mut App) -> &mut String {
        &mut app.sidebar_rename_mut().unwrap().buffer
    }

    #[test]
    fn sidebar_rename_saves_label() {
        crate::global_config::tests::with_temp_config("sidebar-rename", || {
            let mut app = test_multi_app();
            register_test_projects(&app);
            open_sidebar(&mut app, 1);

            handle_sidebar(&mut app, Action::SidebarRename);
            assert_eq!(app.input_mode(), InputMode::SidebarRename);
            assert_eq!(rename_buffer(&mut app), "beta");

            handle_sidebar_rename(&mut app, Action::SearchBackspace);
            assert_eq!(rename_buffer(&mut app), "bet");
            rename_buffer(&mut app).clear();
            for c in "  Bee ".chars() {
                handle_sidebar_rename(&mut app, Action::SearchChar(c));
            }
            handle_sidebar_rename(&mut app, Action::SearchConfirm);

            assert_eq!(app.input_mode(), InputMode::Sidebar);
            assert!(app.sidebar_rename_mut().is_none());
            assert_eq!(app.projects[1].display_name(), "Bee");
            assert_eq!(app.projects[1].config.project_name, "beta");
            let entry = &crate::global_config::list_projects()[1];
            assert_eq!(entry.name, "beta");
            assert_eq!(entry.label.as_deref(), Some("Bee"));
        });
    }

    #[test]
    fn sidebar_rename_to_config_name_clears_label() {
        crate::global_config::tests::with_temp_config("sidebar-rename-clear", || {
            let mut app = test_multi_app();
            register_test_projects(&app);
            crate::global_config::set_project_label(&app.projects[1].id(), Some("Bee")).unwrap();
            app.sync_with_registry(&crate::global_config::list_projects());
            open_sidebar(&mut app, 1);

            handle_sidebar(&mut app, Action::SidebarRename);
            *rename_buffer(&mut app) = "beta".into();
            handle_sidebar_rename(&mut app, Action::SearchConfirm);

            assert_eq!(app.projects[1].label, None);
            assert_eq!(crate::global_config::list_projects()[1].label, None);
        });
    }

    #[test]
    fn sidebar_rename_keeps_target_when_list_shifts() {
        crate::global_config::tests::with_temp_config("sidebar-rename-shift", || {
            let mut app = test_multi_app();
            register_test_projects(&app);
            open_sidebar(&mut app, 1);
            let beta_id = app.projects[1].id();

            handle_sidebar(&mut app, Action::SidebarRename);
            // A reload moves the cursor off beta while the field is open.
            app.sidebar.as_mut().unwrap().selected = 2;
            *rename_buffer(&mut app) = "Bee".into();
            handle_sidebar_rename(&mut app, Action::SearchConfirm);

            assert_eq!(app.find_project(&beta_id).unwrap().display_name(), "Bee");
            assert_eq!(app.projects[2].display_name(), "gamma");
        });
    }

    #[test]
    fn sidebar_rename_rejects_empty_and_duplicate_names() {
        crate::global_config::tests::with_temp_config("sidebar-rename-bad", || {
            let mut app = test_multi_app();
            register_test_projects(&app);
            open_sidebar(&mut app, 1);

            handle_sidebar(&mut app, Action::SidebarRename);
            *rename_buffer(&mut app) = "   ".into();
            handle_sidebar_rename(&mut app, Action::SearchConfirm);
            assert_eq!(app.input_mode(), InputMode::SidebarRename);

            *rename_buffer(&mut app) = "gamma".into();
            handle_sidebar_rename(&mut app, Action::SearchConfirm);
            assert_eq!(app.input_mode(), InputMode::SidebarRename);
            assert_eq!(app.projects[1].display_name(), "beta");

            handle_sidebar_rename(&mut app, Action::SearchCancel);
            assert_eq!(app.input_mode(), InputMode::Sidebar);
            assert!(app.sidebar_rename_mut().is_none());
        });
    }

    #[test]
    fn sidebar_remove_blocks_focused_project() {
        let mut app = test_multi_app();
        open_sidebar(&mut app, 0);

        handle_sidebar(&mut app, Action::SidebarRemove);

        assert_eq!(app.input_mode(), InputMode::Sidebar);
        assert!(app.confirm().is_none());
    }

    #[test]
    fn sidebar_remove_blocks_a_project_whose_board_is_not_saved() {
        let mut app = test_multi_app();
        app.projects[1].mark_save_failed(
            "Couldn't save the beta board: read-only, retrying".into(),
            Instant::now() + Duration::from_secs(5),
        );
        open_sidebar(&mut app, 1);

        handle_sidebar(&mut app, Action::SidebarRemove);

        assert!(app.confirm().is_none());
        assert_eq!(
            app.message(),
            Some((
                "Can't remove 'beta' until its board is saved",
                MessageKind::Warning
            ))
        );
    }

    #[test]
    fn sidebar_remove_unregisters_after_confirm() {
        crate::global_config::tests::with_temp_config("sidebar-remove", || {
            let mut app = test_multi_app();
            register_test_projects(&app);
            open_sidebar(&mut app, 1);
            let beta_id = app.projects[1].id();
            let (tx, _rx) = mpsc::channel();

            handle_sidebar(&mut app, Action::SidebarRemove);
            assert_eq!(app.input_mode(), InputMode::Confirm);
            handle_confirm(&mut app, Action::ConfirmYes, &tx);

            assert_eq!(app.input_mode(), InputMode::Sidebar);
            assert!(app.find_project(&beta_id).is_none());
            assert_eq!(crate::global_config::list_projects().len(), 2);
        });
    }

    #[test]
    fn sidebar_remove_visible_swimlane_drops_its_lane() {
        crate::global_config::tests::with_temp_config("sidebar-remove-lane", || {
            let mut app = test_multi_app();
            register_test_projects(&app);
            let alpha_id = app.projects[0].id();
            let beta_id = app.projects[1].id();
            let gamma_id = app.projects[2].id();
            app.sidebar.as_mut().unwrap().swimlanes =
                vec![alpha_id.clone(), beta_id.clone(), gamma_id.clone()];
            app.focused_swimlane = 2;
            open_sidebar(&mut app, 1);
            let (tx, _rx) = mpsc::channel();

            handle_sidebar(&mut app, Action::SidebarRemove);
            handle_confirm(&mut app, Action::ConfirmYes, &tx);

            assert_eq!(
                app.sidebar.as_ref().unwrap().swimlanes,
                vec![alpha_id, gamma_id.clone()]
            );
            // The focused lane follows gamma to its new position.
            assert_eq!(app.focused_swimlane, 1);
            assert_eq!(app.active_project_id(), gamma_id);
        });
    }

    #[test]
    fn sidebar_remove_cancel_returns_to_sidebar() {
        let mut app = test_multi_app();
        open_sidebar(&mut app, 1);
        let (tx, _rx) = mpsc::channel();

        handle_sidebar(&mut app, Action::SidebarRemove);
        handle_confirm(&mut app, Action::ConfirmNo, &tx);

        assert_eq!(app.input_mode(), InputMode::Sidebar);
        assert_eq!(app.projects.len(), 3);
    }

    #[test]
    fn sidebar_toggle_swimlane_add_remove() {
        let mut app = test_multi_app();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().selected = 1;

        handle_sidebar(&mut app, Action::SidebarToggleSwimlane);
        assert!(app.sidebar.as_ref().unwrap().swimlanes.contains(&beta_id));

        app.sidebar.as_mut().unwrap().selected = 1;
        handle_sidebar(&mut app, Action::SidebarToggleSwimlane);
        assert!(!app.sidebar.as_ref().unwrap().swimlanes.contains(&beta_id));
    }

    #[test]
    fn sidebar_toggle_swimlane_max_three() {
        let mut app = test_multi_app();
        app.sidebar.as_mut().unwrap().swimlanes = vec![
            app.projects[0].id(),
            app.projects[1].id(),
            app.projects[2].id(),
        ];

        app.add_background_project(
            test_config_named("delta"),
            crate::config::AppState::default(),
        );

        app.sidebar.as_mut().unwrap().selected = 3;
        handle_sidebar(&mut app, Action::SidebarToggleSwimlane);
        assert_eq!(app.sidebar.as_ref().unwrap().swimlanes.len(), 3);
        assert!(app.message().is_some());
    }

    #[test]
    fn sidebar_toggle_swimlane_cant_remove_last() {
        let mut app = test_multi_app();
        let alpha_id = app.projects[0].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![alpha_id.clone()];
        app.sidebar.as_mut().unwrap().selected = 0;

        handle_sidebar(&mut app, Action::SidebarToggleSwimlane);
        assert_eq!(app.sidebar.as_ref().unwrap().swimlanes, vec![alpha_id]);
    }

    #[test]
    fn next_prev_swimlane_stop_at_the_edges() {
        let mut app = test_multi_app();
        app.sidebar.as_mut().unwrap().swimlanes = vec![
            app.projects[0].id(),
            app.projects[1].id(),
            app.projects[2].id(),
        ];
        app.focused_swimlane = 0;

        act(&mut app, Action::PrevSwimlane);
        assert_eq!(app.focused_swimlane, 0);

        act(&mut app, Action::NextSwimlane);
        assert_eq!(app.focused_swimlane, 1);

        act(&mut app, Action::NextSwimlane);
        assert_eq!(app.focused_swimlane, 2);

        act(&mut app, Action::NextSwimlane);
        assert_eq!(app.focused_swimlane, 2);

        act(&mut app, Action::PrevSwimlane);
        assert_eq!(app.focused_swimlane, 1);
    }

    #[test]
    fn switching_swimlane_keeps_the_selected_column() {
        let mut app = test_multi_app();
        app.sidebar.as_mut().unwrap().swimlanes = vec![app.projects[0].id(), app.projects[1].id()];
        app.focused_swimlane = 0;
        app.projects[0].cursor.column = Column::CodeReview;
        app.projects[1].cursor.column = Column::Todo;
        app.projects[1].cursor.rows[2] = 7;

        act(&mut app, Action::NextSwimlane);

        assert_eq!(app.active_project().cursor.column, Column::CodeReview);
        assert_eq!(
            app.active_project().cursor.rows[2],
            0,
            "row is clamped to the cards in the new lane's column"
        );
    }

    #[test]
    fn next_swimlane_noop_single() {
        let mut app = test_multi_app();
        app.focused_swimlane = 0;

        act(&mut app, Action::NextSwimlane);
        assert_eq!(app.focused_swimlane, 0);
    }

    // --- High-impact multi-project tests ---

    #[test]
    fn create_issue_on_swimlane_goes_to_correct_project() {
        let mut app = test_multi_app();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![alpha_id, beta_id];
        app.focused_swimlane = 1; // focus beta

        let ctx = app.action_context();
        assert_eq!(ctx.project_id, app.projects[1].id());

        // Open dialog on beta
        app.open_dialog(&ctx);
        assert_eq!(app.input_mode(), InputMode::Dialog);

        if let Some(dialog) = app.dialog_mut() {
            dialog.title.insert_str("Beta issue");
        }

        submit_dialog(&mut app, &ctx, test_channels().action_tx);

        // Verify issue is in beta (projects[1]), not alpha (projects[0])
        assert_eq!(
            app.projects[0].issues.len(),
            1,
            "alpha should still have 1 issue"
        );
        assert_eq!(
            app.projects[1].issues.len(),
            2,
            "beta should now have 2 issues"
        );
        assert!(
            app.projects[1]
                .issues
                .last()
                .unwrap()
                .id
                .starts_with("beta-"),
            "new issue should have beta prefix"
        );
    }

    #[test]
    fn delete_on_swimlane_deletes_from_correct_project() {
        let mut app = test_multi_app();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![alpha_id.clone(), beta_id.clone()];
        app.focused_swimlane = 1; // focus beta

        let ctx = app.action_context();
        // Select first issue in beta
        app.context_project_mut(&ctx).cursor.column = Column::InProgress; // InProgress
        app.context_project_mut(&ctx).cursor.rows[1] = 0;

        act(&mut app, Action::DeleteIssue);
        assert_eq!(app.input_mode(), InputMode::Confirm);

        // Verify ConfirmAction has beta's project_id
        match app.pending_confirm().unwrap() {
            ConfirmAction::DeleteIssue { project_id, .. } => {
                assert_eq!(*project_id, beta_id);
            }
            _ => panic!("expected DeleteIssue"),
        }
    }

    #[test]
    fn enter_collapses_to_single_swimlane() {
        let mut app = test_multi_app();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        let gamma_id = app.projects[2].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![alpha_id, beta_id.clone(), gamma_id];

        assert_eq!(app.visible_swimlane_count(), 3);

        // Select beta in sidebar and press Enter
        open_sidebar(&mut app, 1);

        let post = handle_sidebar(&mut app, Action::SidebarSelect);
        match post {
            PostAction::SwitchProject { id } => {
                assert_eq!(id, beta_id);
            }
            _ => panic!("expected SwitchProject"),
        }

        // Swimlanes should be collapsed to just beta
        assert_eq!(app.sidebar.as_ref().unwrap().swimlanes, vec![beta_id]);
        assert_eq!(app.focused_swimlane, 0);
    }

    #[test]
    fn remove_middle_swimlane_adjusts_focus() {
        let mut app = test_multi_app();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        let gamma_id = app.projects[2].id();
        app.sidebar.as_mut().unwrap().swimlanes =
            vec![alpha_id.clone(), beta_id.clone(), gamma_id.clone()];
        app.focused_swimlane = 2; // focused on gamma (index 2)

        // Remove beta (index 1) via sidebar
        app.sidebar.as_mut().unwrap().selected = 1;
        handle_sidebar(&mut app, Action::SidebarToggleSwimlane);

        // Beta should be gone
        assert_eq!(app.sidebar.as_ref().unwrap().swimlanes.len(), 2);
        assert!(!app.sidebar.as_ref().unwrap().swimlanes.contains(&beta_id));

        // focused_swimlane was 2, removed at position 1, so it should shift to 1
        assert_eq!(app.focused_swimlane, 1);

        // Gamma should still be accessible
        let lanes = app.visible_swimlanes();
        assert_eq!(lanes[1], gamma_id);
    }

    #[test]
    fn pr_data_stays_per_project() {
        let mut app = test_multi_app();

        // Simulate PR data arriving for alpha only
        let pr = crate::types::PrStatus {
            number: 42,
            title: "Alpha PR".to_string(),
            url: "https://github.com/test/alpha/pull/42".to_string(),
            author: "testuser".to_string(),
            state: crate::types::PrState::Open,
            is_draft: false,
            checks: None,
            review: None,
            additions: 10,
            deletions: 5,
            head_branch: "feature".to_string(),
            is_cross_repository: false,
            merge_blocker: None,
            merge_queue: None,
            unresolved_threads: 0,
            unresolved_threads_by_you: 0,
            updated_at: String::new(),
        };
        app.projects[0]
            .live
            .pr_statuses
            .insert("feature".to_string(), pr);

        // Alpha should have PR data
        assert_eq!(app.projects[0].live.pr_statuses.len(), 1);

        // Beta and gamma should NOT
        assert_eq!(app.projects[1].live.pr_statuses.len(), 0);
        assert_eq!(app.projects[2].live.pr_statuses.len(), 0);
    }

    // ================================================================
    // DebugReset: only sets should_quit, no side effects
    // ================================================================

    #[test]
    fn debug_reset_sets_should_quit_when_debug_enabled() {
        let mut config = test_config();
        config.debug = true;
        let state = crate::config::AppState::default();
        let mut app = App::new(config, state);
        assert!(!app.should_quit);

        act(&mut app, Action::DebugReset);

        assert!(app.should_quit);
    }

    #[test]
    fn debug_reset_is_noop_when_debug_disabled() {
        let mut app = test_app(); // debug: false
        assert!(!app.should_quit);

        act(&mut app, Action::DebugReset);

        assert!(!app.should_quit);
    }

    // ================================================================
    // Prune dialog
    // ================================================================

    /// App whose project root is a tempdir holding `names` as fake git
    /// worktrees (dir + `.git` file), plus a `main/` that must be excluded.
    /// The prune dialog discovers worktrees from disk, not the poll cache.
    fn test_app_with_worktrees(names: &[&str]) -> (tempfile::TempDir, App) {
        let dir = tempfile::TempDir::new().unwrap();
        for name in names.iter().chain(&["main"]) {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
            std::fs::write(dir.path().join(name).join(".git"), "gitdir: x").unwrap();
        }
        let mut config = test_config();
        config.project_root = dir.path().to_path_buf();
        let app = App::new(config, crate::config::AppState::default());
        (dir, app)
    }

    #[test]
    fn open_prune_dialog_with_no_candidates_shows_message() {
        let (_dir, mut app) = test_app_with_worktrees(&[]);
        act(&mut app, Action::OpenPruneDialog);
        // Only main/ on disk => no candidates => message, no dialog
        assert!(app.prune_dialog().is_none());
        assert!(app.input_mode() == InputMode::Normal);
        assert!(app
            .message()
            .is_some_and(|(m, _)| m.contains("No worktrees")));
    }

    #[test]
    fn open_prune_dialog_with_candidates_enters_dialog_mode() {
        let (_dir, mut app) = test_app_with_worktrees(&["wt-1"]);
        act(&mut app, Action::OpenPruneDialog);
        assert!(app.prune_dialog().is_some());
        assert_eq!(app.input_mode(), InputMode::PruneDialog);
        // 'main' is excluded
        assert_eq!(app.prune_dialog().unwrap().candidates.len(), 1);
    }

    #[test]
    fn open_prune_dialog_works_without_git_poll_data() {
        // Regression: with a cold poll cache (e.g. a project with hundreds
        // of worktrees whose first poll round hasn't finished), the dialog
        // must still list what's on disk instead of "No worktrees to prune".
        let (_dir, mut app) = test_app_with_worktrees(&["wt-1", "wt-2"]);
        assert!(app.project().live.worktree_branches.is_empty());
        act(&mut app, Action::OpenPruneDialog);
        let dialog = app.prune_dialog().unwrap();
        assert_eq!(dialog.candidates.len(), 2);
        // Unknown status => conservative Keep defaults.
        for c in &dialog.candidates {
            assert!(c.status.is_none());
            assert_eq!(c.action, crate::prune::PruneAction::Keep);
        }
        assert!(dialog.loading, "the missing statuses are being fetched");
    }

    #[test]
    fn late_statuses_set_the_default_unless_the_row_was_touched() {
        use crate::prune::PruneAction;
        use crate::types::WorktreeStatus;

        let (_dir, mut app) = test_app_with_worktrees(&["wt-1", "wt-2", "wt-3"]);
        act(&mut app, Action::OpenPruneDialog);
        act(&mut app, Action::PruneToggle);
        act(&mut app, Action::PruneToggle);

        let clean = WorktreeStatus {
            staged: 0,
            unstaged: 0,
        };
        let dirty = WorktreeStatus {
            staged: 0,
            unstaged: 2,
        };
        let dialog = app.prune_dialog_mut().unwrap();
        dialog.apply_statuses(
            [
                ("wt-1".to_string(), clean),
                ("wt-2".to_string(), clean),
                ("wt-3".to_string(), dirty),
            ]
            .into_iter()
            .collect(),
        );

        assert!(!dialog.loading);
        let actions: Vec<PruneAction> = dialog.candidates.iter().map(|c| c.action).collect();
        assert_eq!(
            actions,
            vec![PruneAction::Keep, PruneAction::Remove, PruneAction::Keep]
        );
    }

    #[test]
    fn prune_cancel_closes_dialog() {
        let (_dir, mut app) = test_app_with_worktrees(&["wt-1"]);
        act(&mut app, Action::OpenPruneDialog);
        act(&mut app, Action::PruneCancel);
        assert!(app.prune_dialog().is_none());
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    #[test]
    fn prune_toggle_flips_action_for_selected_row() {
        let (_dir, mut app) = test_app_with_worktrees(&["wt-1"]);
        act(&mut app, Action::OpenPruneDialog);
        let before = app.prune_dialog().unwrap().candidates[0].action;
        act(&mut app, Action::PruneToggle);
        let after = app.prune_dialog().unwrap().candidates[0].action;
        assert_ne!(before, after);
    }

    #[test]
    fn prune_select_all_remove_and_keep() {
        let (_dir, mut app) = test_app_with_worktrees(&["wt-1", "wt-2"]);
        act(&mut app, Action::OpenPruneDialog);
        act(&mut app, Action::PruneSelectAllKeep);
        for c in &app.prune_dialog().unwrap().candidates {
            assert_eq!(c.action, crate::prune::PruneAction::Keep);
        }
        act(&mut app, Action::PruneSelectAllRemove);
        for c in &app.prune_dialog().unwrap().candidates {
            assert_eq!(c.action, crate::prune::PruneAction::Remove);
        }
    }

    #[test]
    fn prune_confirm_refuses_when_dirty_selected_for_removal() {
        let (_dir, mut app) = test_app_with_worktrees(&["wt-1"]);
        app.project_mut().live.worktree_statuses.insert(
            "wt-1".into(),
            crate::types::WorktreeStatus {
                staged: 1,
                unstaged: 0,
            },
        );
        act(&mut app, Action::OpenPruneDialog);
        // Force Remove despite dirty
        if let Some(d) = app.prune_dialog_mut() {
            d.candidates[0].action = crate::prune::PruneAction::Remove;
        }
        act(&mut app, Action::PruneConfirm);
        // Dialog stays open with an error
        assert!(app.prune_dialog().is_some());
        let err = app.prune_dialog().unwrap().error.clone();
        assert!(err.is_some_and(|s| s.contains("dirty")));
    }

    #[test]
    fn prune_confirm_skips_dirty_and_prunes_the_rest() {
        let (_dir, mut app) = test_app_with_worktrees(&["wt-clean", "wt-dirty"]);
        app.project_mut().live.worktree_statuses.insert(
            "wt-clean".into(),
            crate::types::WorktreeStatus {
                staged: 0,
                unstaged: 0,
            },
        );
        app.project_mut().live.worktree_statuses.insert(
            "wt-dirty".into(),
            crate::types::WorktreeStatus {
                staged: 1,
                unstaged: 0,
            },
        );
        act(&mut app, Action::OpenPruneDialog);
        act(&mut app, Action::PruneSelectAllRemove);
        act(&mut app, Action::PruneConfirm);
        assert!(app.prune_dialog().is_none());
        assert!(app
            .message()
            .is_some_and(|(m, _)| m.contains("Pruning 1 worktree...")));
    }

    #[test]
    fn the_prune_result_counts_worktrees_in_singular_and_plural() {
        use crate::prune::{PruneOutcome, PruneResult, RemoveOutcome};
        let result = |worktree: &str, outcome| PruneResult {
            worktree: worktree.to_string(),
            outcome,
        };

        let one = PruneOutcome {
            results: vec![result("wt-1", RemoveOutcome::Removed)],
        };
        assert_eq!(
            format_prune_result(&one),
            ("Pruned 1 worktree".to_string(), MessageKind::Info)
        );

        let mixed = PruneOutcome {
            results: vec![
                result("wt-1", RemoveOutcome::Removed),
                result("wt-2", RemoveOutcome::Removed),
                result("wt-3", RemoveOutcome::Failed("locked".to_string())),
            ],
        };
        assert_eq!(
            format_prune_result(&mixed),
            (
                "Pruned 2 worktrees, 1 failed (wt-3: locked), see .bork/errors.log".to_string(),
                MessageKind::Warning
            )
        );
    }

    #[test]
    fn prune_confirm_with_no_safe_removals_just_closes() {
        let (_dir, mut app) = test_app_with_worktrees(&["wt-1"]);
        act(&mut app, Action::OpenPruneDialog);
        act(&mut app, Action::PruneSelectAllKeep);
        act(&mut app, Action::PruneConfirm);
        assert!(app.prune_dialog().is_none());
        assert_eq!(app.input_mode(), InputMode::Normal);
    }

    /// `issue`'s card in the August theme, `width` columns wide and as tall as
    /// the theme makes it, after `tweak` adjusts what it is drawn from.
    fn august_card<'a>(
        app: &'a App,
        issue: &'a Issue,
        width: u16,
        tweak: impl FnOnce(&mut crate::ui::card::CardContext<'a>),
    ) -> ratatui::buffer::Buffer {
        use crate::ui::theme::{August, Theme};
        let mut context = crate::ui::card::CardContext {
            issue,
            selected: false,
            marked: false,
            session_alive: false,
            agent_status: crate::types::AgentStatus::Stopped,
            activity: None,
            git_status: None,
            ports: None,
            search_query: "",
            facts: crate::ui::card_facts::CardFacts::gather(app.project(), issue, None),
        };
        tweak(&mut context);
        let size = crate::app::CardSize::Full;
        let height = August.card_height(&context, size);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| August.render_card(frame, &context, frame.area(), size))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn buffer_rows(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
        let area = buffer.area;
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    fn single_pr_issue() -> Issue {
        Issue {
            github_pr_links: vec![LinkedGithubPr {
                number: 1,
                imported: false,
                import_source: None,
            }],
            ..test_issue("bork-1", Column::InProgress)
        }
    }

    #[test]
    fn august_card_with_no_news_is_just_its_title() {
        let app = test_app();
        let issue = test_issue("bork-1", Column::Todo);
        for status in [
            crate::types::AgentStatus::Stopped,
            crate::types::AgentStatus::Idle,
        ] {
            let rows = buffer_rows(&august_card(&app, &issue, 50, |ctx| {
                ctx.agent_status = status;
            }));

            assert_eq!(rows.len(), 3, "{rows:?}");
            assert!(rows[1].contains("Test issue bork-1"), "{rows:?}");
        }
    }

    #[test]
    fn august_card_says_what_a_busy_agent_is_doing() {
        let app = test_app();
        let issue = test_issue("bork-1", Column::InProgress);

        let rows = buffer_rows(&august_card(&app, &issue, 50, |ctx| {
            ctx.agent_status = crate::types::AgentStatus::Busy;
            ctx.activity = Some("Running cargo test");
        }));

        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows[2].contains("● Running cargo test"), "{}", rows[2]);
    }

    #[test]
    fn august_card_shows_what_a_waiting_agent_asks_on_its_own_row() {
        let app = test_app();
        let issue = test_issue("bork-1", Column::InProgress);
        let waiting = |ctx: &mut crate::ui::card::CardContext| {
            ctx.agent_status = crate::types::AgentStatus::WaitingInput;
            ctx.facts.attention = Some(crate::attention::Attention::AgentQuestion);
            ctx.facts.agent.prompt = Some("Which colour do you prefer, red or blue?");
        };

        let rows = buffer_rows(&august_card(&app, &issue, 60, waiting));
        assert_eq!(rows.len(), 5, "{rows:?}");
        assert!(rows[2].contains("◈ question"), "{}", rows[2]);
        assert!(!rows[2].contains("? question"), "{}", rows[2]);
        assert!(
            rows[3].contains("  Which colour do you prefer, red or blue?"),
            "{}",
            rows[3]
        );

        let rows = buffer_rows(&august_card(&app, &issue, 30, waiting));
        assert!(
            rows[3].contains("  Which colour do you p..."),
            "{}",
            rows[3]
        );
    }

    #[test]
    fn august_card_shows_an_unread_reply_and_a_quiet_busy_status() {
        let app = test_app();
        let issue = test_issue("bork-1", Column::InProgress);
        let unread = |question| {
            move |ctx: &mut crate::ui::card::CardContext| {
                ctx.agent_status = crate::types::AgentStatus::Idle;
                ctx.facts.agent.unread_reply = Some(crate::app::UnreadReply {
                    age_secs: Some(12 * 60),
                    question,
                });
            }
        };

        let rows = buffer_rows(&august_card(&app, &issue, 50, unread(None)));
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows[2].contains("◉ replied 12m ago"), "{}", rows[2]);

        let asked = unread(Some("Should I open a PR?"));
        let rows = buffer_rows(&august_card(&app, &issue, 50, asked));
        assert_eq!(rows.len(), 5, "{rows:?}");
        assert!(rows[2].contains("◉ asked 12m ago"), "{}", rows[2]);
        assert!(rows[3].contains("  Should I open a PR?"), "{}", rows[3]);

        let rows = buffer_rows(&august_card(&app, &issue, 50, |ctx| {
            ctx.agent_status = crate::types::AgentStatus::Unknown;
            ctx.facts.agent.quiet_for = Some(2 * 3600);
        }));
        assert!(rows[2].contains("● busy · quiet 2h"), "{}", rows[2]);
    }

    #[test]
    fn august_card_keeps_a_report_after_its_reply_was_read() {
        use crate::types::ReportOutcome;
        let app = test_app();
        let issue = test_issue("bork-1", Column::InProgress);
        for (outcome, status) in [
            (ReportOutcome::Done, "○ done 12m ago"),
            (ReportOutcome::Blocked, "◈ blocked 12m ago"),
        ] {
            let rows = buffer_rows(&august_card(&app, &issue, 50, |ctx| {
                ctx.agent_status = crate::types::AgentStatus::Idle;
                ctx.facts.agent.report = Some(crate::ui::card_facts::WorkReport {
                    outcome,
                    text: "See PR #12",
                    age_secs: Some(12 * 60),
                });
            }));
            assert_eq!(rows.len(), 5, "{rows:?}");
            assert!(rows[2].contains(status), "{}", rows[2]);
            assert!(rows[3].contains("  See PR #12"), "{}", rows[3]);
        }
    }

    #[test]
    fn august_card_marks_a_running_session_before_its_heading() {
        let app = test_app();
        let issue = test_issue("bork-1", Column::InProgress);
        for alive in [false, true] {
            let rows = buffer_rows(&august_card(&app, &issue, 30, |ctx| {
                ctx.session_alive = alive;
            }));

            assert_eq!(rows[0].contains("▶ bork-1"), alive, "{}", rows[0]);
        }
    }

    #[test]
    fn august_card_is_headed_by_its_linear_ticket_then_its_dimmed_id() {
        let app = test_app();
        let issue = Issue {
            linear_links: vec![LinkedLinear {
                id: "id".into(),
                identifier: "ENG-123".into(),
                url: String::new(),
                imported: false,
            }],
            ..test_issue("bork-1", Column::Todo)
        };

        let buffer = august_card(&app, &issue, 40, |_| {});
        let rows = buffer_rows(&buffer);

        assert!(rows[0].contains(" ENG-123 bork-1 "), "{}", rows[0]);
        let id_x = rows[0].chars().position(|c| c == 'b').unwrap() as u16;
        assert_eq!(
            buffer[(id_x, 0)].style().fg,
            crate::ui::styles::dim_style().fg
        );

        // On a narrow card the ticket keeps the room.
        let rows = buffer_rows(&august_card(&app, &issue, 14, |_| {}));
        assert!(rows[0].contains(" ENG-123 "), "{}", rows[0]);
        assert!(!rows[0].contains("bork"), "{}", rows[0]);
    }

    #[test]
    fn august_card_puts_a_single_pr_in_its_bottom_border_in_words() {
        let mut app = stack_test_app(1);
        let pr = app
            .project_mut()
            .live
            .pr_statuses_by_number
            .get_mut(&1)
            .unwrap();
        pr.checks = Some(crate::types::ChecksStatus::Failure);
        pr.additions = 12;
        pr.deletions = 3;

        let rows = buffer_rows(&august_card(&app, &single_pr_issue(), 50, |_| {}));

        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows[2].contains("#1 CI failed +12/-3"), "{}", rows[2]);
    }

    #[test]
    fn august_card_reports_a_failed_queue_run_as_the_queue_not_ci() {
        let mut app = stack_test_app(1);
        let pr = app
            .project_mut()
            .live
            .pr_statuses_by_number
            .get_mut(&1)
            .unwrap();
        // Trunk's own failed check is in the rollup while the queue holds it.
        pr.checks = Some(crate::types::ChecksStatus::Failure);
        pr.merge_queue = Some(crate::types::MergeQueueState::Failed);

        let rows = buffer_rows(&august_card(&app, &single_pr_issue(), 50, |_| {}));

        let bottom = rows.last().unwrap();
        assert!(bottom.contains("#1 queue failed"), "{bottom}");
        assert!(!bottom.contains("CI failed"), "{bottom}");
    }

    #[test]
    fn august_card_drops_uncommitted_changes_first_and_a_pruned_worktree_last() {
        let app = test_app();
        let issue = test_issue("bork-1", Column::InProgress);
        let changes = crate::types::WorktreeStatus {
            staged: 1,
            unstaged: 2,
        };
        let ports = vec![3000];
        let indicators = |width| {
            let rows = buffer_rows(&august_card(&app, &issue, width, |ctx| {
                ctx.git_status = Some(&changes);
                ctx.ports = Some(&ports);
                ctx.facts.pruned = Some("pruned 3d ago".into());
            }));
            rows.last().unwrap().clone()
        };

        let wide = indicators(80);
        let at = |text: &str| wide.find(text).unwrap_or_else(|| panic!("{text}: {wide}"));
        assert!(
            at("3 uncommitted") < at("🔌") && at("🔌") < at("pruned 3d ago"),
            "{wide}"
        );
        let narrow = indicators(40);
        assert!(narrow.contains("pruned 3d ago"), "{narrow}");
        assert!(!narrow.contains("uncommitted"), "{narrow}");
    }

    #[test]
    fn august_card_counts_the_issues_a_rolled_up_card_hides() {
        let app = test_app();
        let issue = test_issue("bork-1", Column::InProgress);

        let rows = buffer_rows(&august_card(&app, &issue, 50, |ctx| {
            ctx.facts.roll_up = Some((3, 1));
        }));

        let bottom = rows.last().unwrap();
        assert!(bottom.contains("▸ 3 hidden, 1 need you"), "{bottom}");
    }

    #[test]
    fn august_card_still_reads_on_a_17_column_board() {
        let mut app = stack_test_app(1);
        app.project_mut()
            .live
            .pr_statuses_by_number
            .get_mut(&1)
            .unwrap()
            .checks = Some(crate::types::ChecksStatus::Failure);
        let issue = Issue {
            linear_links: vec![LinkedLinear {
                id: "id".into(),
                identifier: "ENG-123".into(),
                url: String::new(),
                imported: false,
            }],
            ..single_pr_issue()
        };
        let changes = crate::types::WorktreeStatus {
            staged: 0,
            unstaged: 4,
        };

        let rows = buffer_rows(&august_card(&app, &issue, 17, |ctx| {
            ctx.git_status = Some(&changes);
        }));

        assert!(rows[0].contains("ENG-123"), "{rows:#?}");
        assert!(rows[1].contains("Test issue"), "{rows:#?}");
        let bottom = rows.last().unwrap();
        assert!(bottom.contains("#1"), "{rows:#?}");
        assert!(!bottom.contains("uncommitted"), "{rows:#?}");
    }

    #[test]
    fn august_card_gives_each_stacked_pr_with_a_problem_its_own_row() {
        let mut app = stack_test_app(3);
        for number in [1, 2] {
            app.project_mut()
                .live
                .pr_statuses_by_number
                .get_mut(&number)
                .unwrap()
                .checks = Some(crate::types::ChecksStatus::Failure);
        }
        let issue = Issue {
            github_stack: Some(42),
            ..test_issue("bork-1", Column::InProgress)
        };

        let rows = buffer_rows(&august_card(&app, &issue, 50, |_| {}));

        assert_eq!(rows.len(), 5, "{rows:?}");
        assert!(rows[2].contains("#1 CI failed"), "{}", rows[2]);
        assert!(rows[3].contains("#2 CI failed"), "{}", rows[3]);
        assert!(rows[4].contains("3 PRs"), "{}", rows[4]);
    }

    #[test]
    fn august_card_that_needs_you_gets_a_bar_red_when_broken_and_green_when_ready() {
        let mut app = stack_test_app(1);
        let issue = single_pr_issue();
        let untouched = buffer_rows(&august_card(&app, &issue, 40, |_| {}));
        assert!(
            untouched.iter().all(|row| !row.starts_with('▌')),
            "{untouched:?}"
        );

        let own_pr = app.project().live.pr_statuses_by_number[&1].clone();
        app.project_mut().live.user_prs = vec![own_pr];
        for (checks, color) in [
            (
                crate::types::ChecksStatus::Success,
                ratatui::style::Color::Green,
            ),
            (
                crate::types::ChecksStatus::Failure,
                ratatui::style::Color::Red,
            ),
        ] {
            let live = &mut app.project_mut().live;
            live.pr_statuses_by_number.get_mut(&1).unwrap().checks = Some(checks);
            live.user_prs[0].checks = Some(checks);

            let buffer = august_card(&app, &issue, 40, |_| {});

            assert!(buffer_rows(&buffer).iter().all(|row| row.starts_with('▌')));
            assert_eq!(buffer[(0, 1)].fg, color, "{checks:?}");
        }
    }

    #[test]
    fn august_card_shows_the_cursor_with_a_reversed_heading_and_dims_other_frames() {
        use ratatui::style::Modifier;
        let app = test_app();
        let issue = test_issue("bork-1", Column::Todo);

        let selected = august_card(&app, &issue, 30, |ctx| ctx.selected = true);
        let unselected = august_card(&app, &issue, 30, |_| {});

        let heading = (0..30).find(|&x| selected[(x, 0)].symbol() == "b").unwrap();
        assert!(selected[(heading, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!selected[(0, 0)].modifier.contains(Modifier::DIM));
        assert!(unselected[(0, 0)].modifier.contains(Modifier::DIM));
        assert_eq!(unselected[(0, 0)].symbol(), "╭");
    }

    #[test]
    fn august_board_puts_columns_on_a_rule_and_the_count_below_under_the_last_card() {
        let mut app = test_app();
        app.theme = &crate::ui::theme::August;
        app.project_mut().issues = (1..=6)
            .map(|n| test_issue(&format!("bork-{n}"), Column::Todo))
            .collect();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 18)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &app))
            .unwrap();

        let rows = buffer_rows(terminal.backend().buffer());

        assert!(
            rows.iter().any(|row| row.contains(" To Do 6 ─")),
            "{rows:#?}"
        );
        let at = rows
            .iter()
            .position(|row| row.contains("↓ ") && row.contains(" more"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert!(rows[at - 1].contains('╰'), "{rows:#?}");
        assert!(at + 2 < rows.len(), "pinned to the foot: {rows:#?}");
    }

    #[test]
    fn august_board_puts_the_count_above_on_the_column_rule() {
        let mut app = test_app();
        app.theme = &crate::ui::theme::August;
        app.project_mut().issues = (1..=6)
            .map(|n| test_issue(&format!("bork-{n}"), Column::Todo))
            .collect();
        app.project_mut().cursor.rows[Column::Todo.index()] = 5;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 18)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &app))
            .unwrap();

        let rows = buffer_rows(terminal.backend().buffer());

        let rule = rows
            .iter()
            .find(|row| row.contains(" To Do 6 ─"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert!(rule.contains("↑ ") && rule.contains(" more"), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains("↓ ")), "{rows:#?}");
    }

    #[test]
    fn august_board_frames_the_placeholder_of_an_empty_selected_column() {
        let mut app = test_app();
        app.theme = &crate::ui::theme::August;
        app.project_mut().issues.clear();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &app))
            .unwrap();

        let rows = buffer_rows(terminal.backend().buffer());

        let framed: Vec<_> = rows
            .iter()
            .filter(|row| row.contains("│ no issues"))
            .collect();
        assert_eq!(framed.len(), 1, "{rows:#?}");
        assert_eq!(
            rows.iter()
                .map(|row| row.matches("no issues").count())
                .sum::<usize>(),
            4,
            "{rows:#?}"
        );
    }
}
