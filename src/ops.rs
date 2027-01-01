//! CLI-side issue operations. The CLI is a short-lived process with no
//! in-memory board, so every write goes through [`with_state`] (or
//! [`with_issue`] on top of it): take the project's state lock, load, mutate,
//! save. Nothing else in the CLI should call `config::save_state`.
//!
//! The shared, testable mutation *logic* lives on the domain types (e.g.
//! [`Issue::move_to_column`] owns the `done_at` invariant, [`Issue::build`]
//! owns the create invariants) and in the pure functions here that take the
//! issue list ([`set_linked`], [`soft_delete`], [`restore_deleted`]). The TUI
//! (`handler`/`app`) calls those same functions but defers persistence: it
//! mutates the in-memory board and `mark_dirty()`s, and the main loop flushes
//! (via `flush_project_state`, which merges any external CLI write first).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::agent_config;
use crate::agent_state::{AgentSnapshot, AgentState};
use crate::clock::{unix_now, unix_now_millis};
use crate::config::{self, AppConfig, AppState};
use crate::external::agent;
use crate::external::agent_hook::one_line;
use crate::types::{
    AgentKind, AgentMode, AgentStatus, Column, DeletedIssue, Issue, IssueDraft, IssueKind,
    IssueReport, ReportOutcome,
};
use crate::ui::styles::truncate;
use crate::worktree;
use serde::Serialize;

thread_local! {
    /// Project roots this thread is inside a [`with_state`] call for.
    static WRITING: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// Change a project's state from the CLI: takes the state lock, loads the
/// state, runs `mutate`, and saves when it changed something. An error from
/// `mutate` saves nothing. Use this (or [`with_issue`]) for every CLI write,
/// so concurrent bork commands can't lose each other's updates.
///
/// Other bork commands wait for the lock, so keep slow work (teardown
/// scripts, git, network, killing a session) outside `mutate`: read what it
/// needs first, like [`archive_issue`]. Calling an `ops` writer for the same
/// project from inside `mutate` would wait on its own lock forever, so that
/// fails instead.
pub fn with_state<T>(
    project_root: &Path,
    mutate: impl FnOnce(&mut AppState) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if WRITING.with_borrow(|roots| roots.iter().any(|root| root == project_root)) {
        anyhow::bail!(
            "bork bug: nested state write for {}",
            project_root.display()
        );
    }
    WRITING.with_borrow_mut(|roots| roots.push(project_root.to_path_buf()));
    let result = config::with_state_lock(project_root, || {
        let mut state = config::load_state(project_root);
        let before = serde_json::to_vec(&state)?;
        let result = mutate(&mut state)?;
        if serde_json::to_vec(&state)? != before {
            config::save_state(&state, project_root)?;
        }
        Ok(result)
    });
    WRITING.with_borrow_mut(|roots| roots.retain(|root| root != project_root));
    result
}

/// [`with_state`] for a change to one issue, found by `issue_id` as the user
/// typed it. Fails without saving when the issue doesn't exist.
pub fn with_issue<T>(
    project_root: &Path,
    issue_id: &str,
    mutate: impl FnOnce(&mut Issue) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    with_state(project_root, |state| {
        mutate(find_issue_mut(&mut state.issues, issue_id)?)
    })
}

/// Whether two issue ids name the same issue. Ids from user input (CLI args,
/// `BORK_ISSUE_ID`, stored links) may differ in case from the stored id, so
/// compare with this, or look the issue up with [`find_issue`], instead of
/// `==`.
pub fn same_issue_id(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || issue_id_key(a) == issue_id_key(b)
}

/// The lowercased form of an issue id, for set and map keys (what
/// [`linked_component`] returns).
pub fn issue_id_key(id: &str) -> String {
    id.to_lowercase()
}

/// Position of the issue with `id`, as typed by the user, or an error naming
/// it.
pub fn find_issue_index(issues: &[Issue], id: &str) -> anyhow::Result<usize> {
    issues
        .iter()
        .position(|i| same_issue_id(&i.id, id))
        .ok_or_else(|| anyhow::anyhow!("Issue '{}' not found", id))
}

/// The issue with `id`, as typed by the user, or an error naming it.
pub fn find_issue<'a>(issues: &'a [Issue], id: &str) -> anyhow::Result<&'a Issue> {
    Ok(&issues[find_issue_index(issues, id)?])
}

/// Mutable [`find_issue`].
pub fn find_issue_mut<'a>(issues: &'a mut [Issue], id: &str) -> anyhow::Result<&'a mut Issue> {
    let idx = find_issue_index(issues, id)?;
    Ok(&mut issues[idx])
}

pub fn next_issue_id(issues: &[Issue], deleted: &[DeletedIssue], project_name: &str) -> String {
    next_issue_id_after(issues, deleted, project_name, 0)
}

/// Next free `{project}-{n}` ID, skipping `offset` extra slots. The offset
/// supports batch-creating issues before any of them is pushed to the list.
/// Deleted issues still hold their IDs, so restoring one never clashes.
pub fn next_issue_id_after(
    issues: &[Issue],
    deleted: &[DeletedIssue],
    project_name: &str,
    offset: u32,
) -> String {
    let ids = issues
        .iter()
        .chain(deleted.iter().map(|entry| &entry.issue))
        .map(|issue| issue.id.as_str());
    next_issue_id_past(ids, project_name, offset)
}

/// [`next_issue_id_after`] over bare ids, for a caller that has to look at
/// more than one board (the TUI's and the one on disk).
pub fn next_issue_id_past<'a>(
    ids: impl IntoIterator<Item = &'a str>,
    project_name: &str,
    offset: u32,
) -> String {
    let max_num = ids
        .into_iter()
        .filter_map(|id| allocated_number(id, project_name))
        .max()
        .unwrap_or(0);
    format!("{project_name}-{}", max_num + 1 + offset)
}

/// The number in an id of the `{project}-{n}` form that [`next_issue_id`]
/// hands out. Other ids (a Linear identifier) name something outside bork.
pub fn allocated_number(id: &str, project_name: &str) -> Option<u32> {
    id.strip_prefix(project_name)?
        .strip_prefix('-')?
        .parse()
        .ok()
}

/// Position of the deleted entry for `id`, or an error naming it. With
/// `deleted_at`, only that exact entry matches.
fn find_deleted_index(
    deleted: &[DeletedIssue],
    id: &str,
    deleted_at: Option<u64>,
) -> anyhow::Result<usize> {
    deleted
        .iter()
        .position(|entry| {
            same_issue_id(&entry.issue.id, id) && deleted_at.is_none_or(|at| entry.deleted_at == at)
        })
        .ok_or_else(|| anyhow::anyhow!("No deleted issue '{}'", id))
}

pub struct ListOptions {
    pub column: Option<Column>,
    pub json: bool,
    /// When set, restrict output to the connected component of links that
    /// contains this issue id (the anchor plus everything reachable via links).
    pub linked: Option<String>,
}

/// Whether `issue` is linked to an orchestrator that is still at work.
pub fn has_orchestrator(issues: &[Issue], issue: &Issue) -> bool {
    issue.linked_issues.iter().any(|id| {
        find_issue(issues, id).is_ok_and(|linked| {
            linked.kind == IssueKind::Orchestrator && linked.column != Column::Done
        })
    })
}

/// Longest report, in characters. It is a summary for a card and a one-line
/// `wait`, not the work itself.
const MAX_REPORT_CHARS: usize = 500;

/// Saves what an agent says about its work, replacing its last report.
/// Returns the issue's id as stored.
pub fn report_issue(
    project_root: &Path,
    issue_id: &str,
    outcome: ReportOutcome,
    text: &str,
) -> anyhow::Result<String> {
    let Some(text) = one_line(text, usize::MAX) else {
        anyhow::bail!("the report is empty");
    };
    let length = text.chars().count();
    if length > MAX_REPORT_CHARS {
        anyhow::bail!("the report is {length} characters; keep it under {MAX_REPORT_CHARS}");
    }
    with_issue(project_root, issue_id, |issue| {
        if issue.kind == IssueKind::NonAgentic {
            anyhow::bail!("{} is a todo card, which has no agent", issue.id);
        }
        issue.report = Some(IssueReport {
            outcome,
            text,
            at: unix_now_millis(),
        });
        Ok(issue.id.clone())
    })
}

/// Connected component of the link graph containing `anchor` (BFS over
/// `linked_issues`). Returns lowercased ids, including the anchor itself.
pub fn linked_component(issues: &[Issue], anchor: &str) -> HashSet<String> {
    let by_id: HashMap<String, &Issue> = issues.iter().map(|i| (issue_id_key(&i.id), i)).collect();
    let mut seen = HashSet::new();
    let mut queue = vec![issue_id_key(anchor)];
    while let Some(id) = queue.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(issue) = by_id.get(&id) {
            for linked in &issue.linked_issues {
                let next = issue_id_key(linked);
                if !seen.contains(&next) {
                    queue.push(next);
                }
            }
        }
    }
    seen
}

/// Lowercased ids a rolled-up `orchestrator` hides: everything reachable from
/// it through links without passing an orchestrator. A sub-issue's own spawns
/// link only to that sub-issue, and links are symmetric, so going through a
/// sub-orchestrator would lead back up to its parent's issues.
pub fn rolled_up_group<'a>(issues: &'a [Issue], orchestrator: &'a Issue) -> HashSet<String> {
    let by_id: HashMap<String, &Issue> = issues.iter().map(|i| (i.id.to_lowercase(), i)).collect();
    let lowercased = |ids: &'a [String]| ids.iter().map(|id| id.to_lowercase());
    let mut group = HashSet::new();
    let mut queue: Vec<String> = lowercased(&orchestrator.linked_issues).collect();
    while let Some(id) = queue.pop() {
        let Some(issue) = by_id.get(&id) else {
            continue;
        };
        if issue.kind == IssueKind::Orchestrator || !group.insert(id) {
            continue;
        }
        queue.extend(lowercased(&issue.linked_issues));
    }
    group
}

/// Hidden ids per rolled-up orchestrator, keyed by its lowercased id.
pub type RolledUpGroups = HashMap<String, HashSet<String>>;

pub fn rolled_up_groups(issues: &[Issue]) -> RolledUpGroups {
    issues
        .iter()
        .filter(|issue| issue.rolled_up)
        .map(|orchestrator| {
            (
                orchestrator.id.to_lowercase(),
                rolled_up_group(issues, orchestrator),
            )
        })
        .collect()
}

pub fn list_issues(project_root: &Path, opts: &ListOptions) -> anyhow::Result<String> {
    let state = config::load_state(project_root);
    let config = config::load_config_from(project_root);

    let component = opts
        .linked
        .as_deref()
        .map(|anchor| linked_component(&state.issues, anchor));

    let issues: Vec<&Issue> = state
        .issues
        .iter()
        .filter(|i| opts.column.is_none() || Some(i.column) == opts.column)
        .filter(|i| {
            component
                .as_ref()
                .is_none_or(|c| c.contains(&issue_id_key(&i.id)))
        })
        .collect();

    let agents = AgentSnapshot::take(&config);
    if opts.json {
        let views: Vec<IssueView> = issues
            .iter()
            .map(|issue| IssueView::new(issue, agents.agent(issue)))
            .collect();
        return Ok(serde_json::to_string_pretty(&views)?);
    }

    if issues.is_empty() {
        return Ok("No issues found.".to_string());
    }

    Ok(format_issue_table(&issues, &agents))
}

/// An issue as `--json` prints it: its stored fields, and what its agent is
/// doing now.
#[derive(Serialize)]
struct IssueView<'a> {
    #[serde(flatten)]
    issue: &'a Issue,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_status: Option<AgentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_asks: Option<String>,
    /// The live session the agent runs in.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_session: Option<String>,
    /// The agent got a prompt after the issue's `report`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    report_outdated: bool,
}

impl<'a> IssueView<'a> {
    fn new(issue: &'a Issue, agent: Option<AgentState>) -> Self {
        let agent_status = agent.as_ref().map(|agent| agent.status);
        let report_outdated =
            issue.report.is_some() && agent.as_ref().is_some_and(|agent| agent.report.is_none());
        let live = agent.filter(|agent| agent.status != AgentStatus::Stopped);
        Self {
            issue,
            agent_status,
            agent_asks: live.as_ref().and_then(|agent| agent.asks.clone()),
            agent_session: live.map(|agent| agent.session),
            report_outdated,
        }
    }
}

/// Deleted issues that can still be restored, newest first.
pub fn list_deleted(project_root: &Path, json: bool) -> anyhow::Result<String> {
    let state = config::load_state(project_root);
    let mut entries: Vec<&DeletedIssue> = state.deleted_issues.iter().collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.deleted_at));

    if json {
        return Ok(serde_json::to_string_pretty(&entries)?);
    }
    if entries.is_empty() {
        return Ok("No deleted issues.".to_string());
    }

    let now = unix_now();
    let headers = ["ID", "TITLE", "KIND", "DELETED", "LINKS"];
    let rows: Vec<[String; 5]> = entries
        .iter()
        .map(|entry| {
            [
                entry.issue.id.clone(),
                truncate(&entry.issue.title, 40),
                entry.issue.kind.to_string(),
                format!("{} ago", format_age(now.saturating_sub(entry.deleted_at))),
                entry.issue.linked_issues.join(", "),
            ]
        })
        .collect();
    Ok(format_table(&headers, &rows))
}

pub fn format_age(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn format_table<const N: usize>(headers: &[&str; N], rows: &[[String; N]]) -> String {
    let widths: [usize; N] = std::array::from_fn(|col| {
        let max_row_w = rows.iter().map(|r| r[col].chars().count()).max();
        headers[col].len().max(max_row_w.unwrap_or(0))
    });
    let mut out = String::new();
    for row in std::iter::once(&headers.map(str::to_string)).chain(rows) {
        let line: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{:<width$}", cell, width = width))
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn format_issue_table(issues: &[&Issue], agents: &AgentSnapshot) -> String {
    let headers = [
        "ID", "TITLE", "COLUMN", "STATUS", "AGENT", "MODE", "WORKTREE",
    ];

    let rows: Vec<[String; 7]> = issues
        .iter()
        .map(|i| {
            [
                i.id.clone(),
                truncate(&i.title, 40),
                i.column.to_string(),
                agents
                    .agent(i)
                    .map(|agent| match agent.report {
                        Some(report) if agent.status != AgentStatus::Busy => {
                            format!("{} ({})", agent.status, report.outcome)
                        }
                        _ => agent.status.to_string(),
                    })
                    .unwrap_or_default(),
                i.agent_kind.to_string(),
                i.agent_mode.to_string(),
                i.worktree.clone().unwrap_or_default(),
            ]
        })
        .collect();

    format_table(&headers, &rows)
}

#[derive(Default)]
pub struct CreateOptions {
    pub title: String,
    pub column: Option<Column>,
    pub agent_kind: Option<AgentKind>,
    pub agent_mode: Option<AgentMode>,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub kind: Option<IssueKind>,
}

/// Reject a `--model` value the agent can't take: blank, flag-like, or an
/// agent with no model flag.
fn validate_model(model: &str, agent_kind: AgentKind) -> anyhow::Result<()> {
    if model.trim().is_empty() {
        anyhow::bail!("--model can't be empty");
    }
    if model.starts_with('-') {
        anyhow::bail!("--model value '{}' looks like a flag", model);
    }
    if !agent::supports_model(agent_kind) {
        anyhow::bail!(
            "{} doesn't support --model; set the model in its own config or use another agent",
            agent_kind
        );
    }
    Ok(())
}

/// Mode for a new issue when none is chosen: the configured `default_mode`,
/// else yolo for agents that support it and build for the rest.
pub fn default_agent_mode(config: &config::AppConfig, agent_kind: AgentKind) -> AgentMode {
    if let Some(mode) = config.agent_mode {
        return mode;
    }
    if agent::supports_yolo(agent_kind) {
        AgentMode::Yolo
    } else {
        AgentMode::Build
    }
}

pub fn create_issue(project_root: &Path, opts: CreateOptions) -> anyhow::Result<Issue> {
    let config = &config::load_config_from(project_root);
    with_state(project_root, |state| {
        let id = next_issue_id(&state.issues, &state.deleted_issues, &config.project_name);
        let column = opts.column.unwrap_or(Column::Todo);
        let kind = opts.kind.unwrap_or(IssueKind::Agentic);
        let agent_kind = opts
            .agent_kind
            .unwrap_or_else(|| agent_config::default_agent_for(config));
        let agent_mode = opts
            .agent_mode
            .unwrap_or_else(|| default_agent_mode(config, agent_kind));
        if let Some(model) = opts.model.as_deref() {
            validate_model(model, agent_kind)?;
        }

        let issue = Issue::build(
            IssueDraft {
                id,
                title: opts.title,
                column,
                agent_kind,
                kind,
                agent_mode,
                prompt: opts.prompt,
                model: opts.model,
            },
            unix_now(),
        );

        state.issues.push(issue.clone());
        Ok(issue)
    })
}

#[derive(Default)]
pub struct UpdateOptions {
    pub title: Option<String>,
    pub column: Option<Column>,
    pub agent_kind: Option<AgentKind>,
    pub agent_mode: Option<AgentMode>,
    pub prompt: Option<String>,
    /// New model; an empty string clears it.
    pub model: Option<String>,
    pub kind: Option<IssueKind>,
    /// Existing session id to attach under the issue's (new) agent.
    pub session: Option<String>,
}

/// Attach `session_id` to `issue`'s current agent so its next launch resumes
/// it. `exists` is the agent's `has_session` check, injected for tests.
/// Returns whether the live tmux session must be killed first.
fn attach_session(
    issue: &mut Issue,
    session_id: String,
    exists: impl Fn(AgentKind, &str) -> bool,
) -> anyhow::Result<bool> {
    let session_id = session_id.trim().to_string();
    if session_id.is_empty() {
        anyhow::bail!(
            "{}: session id is empty; use `bork issue reset-session {}` to forget a session",
            issue.id,
            issue.id
        );
    }
    if !issue.kind.is_agentic() {
        anyhow::bail!(
            "{} is a {} issue; only agentic issues have agent sessions",
            issue.id,
            issue.kind
        );
    }
    let agent = issue.agent_kind;
    if !exists(agent, &session_id) {
        anyhow::bail!("{agent} has no session '{session_id}'");
    }
    Ok(issue.attach_session(session_id))
}

pub fn update_issue(
    project_root: &Path,
    issue_id: &str,
    opts: UpdateOptions,
) -> anyhow::Result<Issue> {
    // git runs before the state lock is taken. Only becoming an orchestrator
    // asks whether the worktree is still in use.
    let worktree_clean =
        opts.kind == Some(IssueKind::Orchestrator) && worktree_is_clean(project_root, issue_id);
    with_issue(project_root, issue_id, |issue| {
        if let Some(title) = opts.title {
            issue.title = title;
        }
        if let Some(column) = opts.column {
            issue.move_to_column(column, unix_now());
        }
        let mut session_stale = false;
        if let Some(agent_kind) = opts.agent_kind {
            session_stale |= issue.set_agent_kind(agent_kind);
        }
        if let Some(agent_mode) = opts.agent_mode {
            issue.agent_mode = agent_mode;
        }
        // After the agent change, which clears the model, so `--agent X --model Y`
        // validates Y against X and keeps it.
        if let Some(model) = opts.model {
            if model.is_empty() {
                issue.model = None;
            } else {
                validate_model(&model, issue.agent_kind)?;
                issue.model = Some(model);
            }
        }
        if let Some(prompt) = opts.prompt {
            if prompt.is_empty() {
                issue.prompt = None;
            } else {
                issue.prompt = Some(prompt);
            }
        }
        // Keeps the session: `tell_agent_of_kind_change` briefs the agent.
        if let Some(kind) = opts.kind {
            let _ = issue.set_kind(kind, worktree_clean);
        }
        // After the agent change, so `--agent X --session S` attaches to X.
        if let Some(session_id) = opts.session {
            session_stale |= attach_session(issue, session_id, |agent, sid| {
                agent::provider(agent).has_session(project_root, sid)
            })?;
        }

        if session_stale {
            // Kill any live session so it isn't re-attached with the old agent's
            // process, or a conversation other than the attached session. A failed cleanup aborts here, before
            // the state is saved, so it cannot leave an untracked old agent
            // running against saved changes. Only this update knows the
            // session is stale, so the kill has to hold the state lock.
            let config = config::load_config_from(project_root);
            agent::terminate_session(project_root, &issue.session_name(&config.project_name))?;
        }

        Ok(issue.clone())
    })
}

/// Whether the issue's worktree has no uncommitted changes. One that can't be
/// checked counts as in use, so a kind change keeps it linked.
fn worktree_is_clean(project_root: &Path, issue_id: &str) -> bool {
    let state = config::load_state(project_root);
    let Ok(issue) = find_issue(&state.issues, issue_id) else {
        return false;
    };
    let Some(worktree) = issue.worktree.as_deref() else {
        return true;
    };
    matches!(
        crate::worktree::uncommitted_changes(&project_root.join(worktree)),
        Ok(false)
    )
}

/// After a kind change that crossed the orchestrator boundary: tell the
/// issue's live session about its new role. Returns `false` when nothing is
/// running; the issue then stays marked and its next launch resumes with
/// the brief.
pub fn tell_agent_of_kind_change(project_root: &Path, issue: &Issue) -> anyhow::Result<bool> {
    let config = config::load_config_from(project_root);
    if !agent::deliver_kind_brief(issue, &config)? {
        return Ok(false);
    }
    with_issue(project_root, &issue.id, |stored| {
        stored.kind_brief_pending = false;
        Ok(true)
    })
}

/// Store a launch's result for `bork issue launch` run by hand, when no TUI
/// or `bork issue start` is waiting to do it. A lost session with no new id
/// to replace it is dropped, so the next launch doesn't retry the dead one.
pub fn record_launch(
    project_root: &Path,
    launched: &Issue,
    session_id: Option<String>,
    setup_ran: bool,
    replaced_lost_session: bool,
) -> anyhow::Result<()> {
    with_issue(project_root, &launched.id, |issue| {
        // Only drop the id this launch found dead, not one a later launch stored.
        let forget_lost = replaced_lost_session
            && session_id.is_none()
            && issue.accepts_launch_result(launched.kind, launched.agent_kind)
            && issue.current_session_id() == launched.current_session_id();
        issue.record_launch(launched.kind, launched.agent_kind, session_id, setup_ran);
        if forget_lost {
            issue.forget_session(launched.agent_kind);
        }
        Ok(())
    })
}

/// Store `bork issue start`'s launch result: move a Todo card to In Progress
/// and record the session. With `link_to`, also links the started issue to
/// that one in the same write. Returns the linked issue's stored id, or None
/// when `link_to` isn't an issue in this project.
pub fn record_start(
    project_root: &Path,
    launched: &Issue,
    session_id: Option<String>,
    setup_ran: bool,
    link_to: Option<&str>,
) -> anyhow::Result<Option<String>> {
    with_state(project_root, |state| {
        if let Ok(saved) = find_issue_mut(&mut state.issues, &launched.id) {
            if saved.column == Column::Todo {
                saved.column = Column::InProgress;
            }
            saved.record_launch(launched.kind, launched.agent_kind, session_id, setup_ran);
        }
        let linked_to = link_to
            .and_then(|target| set_linked(&mut state.issues, &launched.id, target, true).ok())
            .map(|(_, target_id)| target_id);
        Ok(linked_to)
    })
}

pub struct SessionReset {
    pub issue_id: String,
    pub agent: AgentKind,
    pub removed: bool,
}

/// Forget the stored session for `agent` (default: the issue's agent) so the
/// next launch starts fresh. Kills the live session when it runs that agent,
/// since re-attaching it would keep the old conversation going.
pub fn reset_session(
    project_root: &Path,
    issue_id: &str,
    agent: Option<AgentKind>,
) -> anyhow::Result<SessionReset> {
    let config = config::load_config_from(project_root);
    let state = config::load_state(project_root);
    let issue = find_issue(&state.issues, issue_id)?;
    let agent = agent.unwrap_or(issue.agent_kind);
    let checked = issue.sessions.get(&agent).cloned();

    // Kill first so a failed cleanup aborts before the state is saved.
    if issue.forgetting_kills_session(agent) {
        agent::terminate_session(project_root, &issue.session_name(&config.project_name))?;
    }

    with_issue(project_root, issue_id, |issue| {
        // Not a session stored since the check above: its pane wasn't killed.
        let removed = checked.is_some() && issue.sessions.get(&agent) == checked.as_ref();
        if removed {
            issue.forget_session(agent);
        }
        Ok(SessionReset {
            issue_id: issue.id.clone(),
            agent,
            removed,
        })
    })
}

pub fn delete_issue(project_root: &Path, issue_id: &str) -> anyhow::Result<Issue> {
    let config = config::load_config_from(project_root);
    let state = config::load_state(project_root);
    let session_name = find_issue(&state.issues, issue_id)?.session_name(&config.project_name);
    agent::terminate_session(project_root, &session_name)?;

    with_state(project_root, |state| {
        let idx = find_issue_index(&state.issues, issue_id)?;
        let removed = soft_delete(
            &mut state.issues,
            &mut state.deleted_issues,
            idx,
            unix_now(),
        );
        Ok(removed.issue)
    })
}

/// Move `issues[idx]` to the deleted list and strip its id from the other
/// issues' links. The deleted entry keeps the issue's own `linked_issues`, so
/// [`restore_deleted`] can put both sides back. Its saved plans stay until the
/// entry is purged.
pub fn soft_delete(
    issues: &mut Vec<Issue>,
    deleted: &mut Vec<DeletedIssue>,
    idx: usize,
    now: u64,
) -> DeletedIssue {
    let issue = issues.remove(idx);
    remove_link_references(issues, &issue.id);
    deleted.retain(|entry| !same_issue_id(&entry.issue.id, &issue.id));
    let entry = DeletedIssue {
        issue,
        deleted_at: now,
    };
    deleted.push(entry.clone());
    entry
}

/// Put a deleted issue back on the board with its original id and fields.
/// With `deleted_at`, only that exact entry is restored (undo uses this, so it
/// never brings back a later delete of the same id). Links are re-added on the
/// issues that still exist; links to issues that are gone are dropped.
pub fn restore_deleted(
    issues: &mut Vec<Issue>,
    deleted: &mut Vec<DeletedIssue>,
    issue_id: &str,
    deleted_at: Option<u64>,
) -> anyhow::Result<Issue> {
    let pos = find_deleted_index(deleted, issue_id, deleted_at)?;
    if find_issue_index(issues, issue_id).is_ok() {
        anyhow::bail!(
            "Can't restore {}: an issue with that id is already on the board",
            deleted[pos].issue.id
        );
    }
    let mut issue = deleted.remove(pos).issue;
    restore_links(issues, deleted, &mut issue);
    issues.push(issue.clone());
    Ok(issue)
}

/// Re-add `restored`'s id to every issue it links to, keeping links symmetric.
/// A link to an issue that is still deleted is handed to that issue's entry,
/// so restoring it later reconnects both sides whatever the restore order.
/// Links to issues that are gone for good are dropped.
fn restore_links(issues: &mut [Issue], deleted: &mut [DeletedIssue], restored: &mut Issue) {
    restored.linked_issues.retain(|linked_id| {
        if let Ok(other) = find_issue_mut(issues, linked_id) {
            other.add_link(&restored.id);
            return true;
        }
        if let Ok(idx) = find_deleted_index(deleted, linked_id, None) {
            deleted[idx].issue.add_link(&restored.id);
        }
        false
    });
}

/// Deleted entries older than `keep_days`, removed from `deleted`.
pub fn take_expired(
    deleted: &mut Vec<DeletedIssue>,
    now: u64,
    keep_days: u64,
) -> Vec<DeletedIssue> {
    let max_age = keep_days.saturating_mul(86_400);
    let (expired, kept) = std::mem::take(deleted)
        .into_iter()
        .partition(|entry| now.saturating_sub(entry.deleted_at) >= max_age);
    *deleted = kept;
    expired
}

pub fn restore_issue(project_root: &Path, issue_id: &str) -> anyhow::Result<Issue> {
    with_state(project_root, |state| {
        restore_deleted(&mut state.issues, &mut state.deleted_issues, issue_id, None)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgeTarget<'a> {
    One(&'a str),
    All,
    /// Entries older than the `keep_deleted_days` config.
    Expired,
}

/// Permanently remove deleted issues and their saved plans. Returns the
/// purged entries.
pub fn purge_deleted(
    project_root: &Path,
    target: PurgeTarget<'_>,
) -> anyhow::Result<Vec<DeletedIssue>> {
    let (purged, issues) = with_state(project_root, |state| {
        let purged = match target {
            PurgeTarget::One(issue_id) => {
                let pos = find_deleted_index(&state.deleted_issues, issue_id, None)?;
                vec![state.deleted_issues.remove(pos)]
            }
            PurgeTarget::All => std::mem::take(&mut state.deleted_issues),
            PurgeTarget::Expired => {
                let keep_days = config::load_config_from(project_root).keep_deleted_days;
                take_expired(&mut state.deleted_issues, unix_now(), keep_days)
            }
        };
        // The board is only needed to check the purged ids against.
        let issues = if purged.is_empty() {
            Vec::new()
        } else {
            state.issues.clone()
        };
        Ok((purged, issues))
    })?;
    // After the save, so a failed save keeps the plans of entries still listed.
    remove_purged_plans(project_root, &issues, &purged)?;
    Ok(purged)
}

/// Remove the saved plans of purged issues. Skips an id that is back on the
/// board (restored by another writer), since the plan is its own again.
pub fn remove_purged_plans(
    project_root: &Path,
    issues: &[Issue],
    purged: &[DeletedIssue],
) -> anyhow::Result<()> {
    let mut failed = Vec::new();
    for entry in purged {
        let id = &entry.issue.id;
        if find_issue_index(issues, id).is_ok() {
            continue;
        }
        if let Err(e) = crate::issue_plan::remove_saved_plans(project_root, id) {
            failed.push(format!("{id}: {e:#}"));
        }
    }
    if !failed.is_empty() {
        anyhow::bail!("Couldn't remove saved plans ({})", failed.join("; "));
    }
    Ok(())
}

/// Drop `removed_id` from every issue's `linked_issues`, keeping links symmetric
/// after an issue is deleted or archived.
pub fn remove_link_references(issues: &mut [Issue], removed_id: &str) {
    for issue in issues.iter_mut() {
        issue.remove_link(removed_id);
    }
}

/// Add (`linked`) or remove the link between issues `a` and `b`, on both
/// sides: links are symmetric, so each issue records the other's id. The one
/// place a link between two live issues changes, for the CLI and the TUI link
/// picker alike. Both issues must be in `issues`; a self-link is rejected.
/// Returns the stored ids of `a` and `b`.
pub fn set_linked(
    issues: &mut [Issue],
    a: &str,
    b: &str,
    linked: bool,
) -> anyhow::Result<(String, String)> {
    let idx_a = find_issue_index(issues, a)?;
    let idx_b = find_issue_index(issues, b)?;
    if linked && idx_a == idx_b {
        anyhow::bail!("Cannot link an issue to itself");
    }

    let id_a = issues[idx_a].id.clone();
    let id_b = issues[idx_b].id.clone();
    for (idx, other) in [(idx_a, &id_b), (idx_b, &id_a)] {
        if linked {
            issues[idx].add_link(other);
        } else {
            issues[idx].remove_link(other);
        }
    }
    Ok((id_a, id_b))
}

/// Tie two issues together (see [`set_linked`]).
pub fn link_issues(project_root: &Path, a: &str, b: &str) -> anyhow::Result<(String, String)> {
    with_state(project_root, |state| {
        set_linked(&mut state.issues, a, b, true)
    })
}

/// Remove the link between two issues (see [`set_linked`]).
pub fn unlink_issues(project_root: &Path, a: &str, b: &str) -> anyhow::Result<(String, String)> {
    with_state(project_root, |state| {
        set_linked(&mut state.issues, a, b, false)
    })
}

pub fn show_issue(project_root: &Path, issue_id: &str, json: bool) -> anyhow::Result<String> {
    let state = config::load_state(project_root);
    let issue = find_issue(&state.issues, issue_id)?;
    let config = config::load_config_from(project_root);
    let view = IssueView::new(issue, AgentSnapshot::take(&config).agent(issue));

    if json {
        return Ok(serde_json::to_string_pretty(&view)?);
    }

    let mut out = String::new();
    let _ = writeln!(out, "ID:       {}", issue.id);
    let _ = writeln!(out, "Title:    {}", issue.title);
    let _ = writeln!(out, "Kind:     {}", issue.kind);
    let _ = writeln!(out, "Column:   {}", issue.column);
    let _ = writeln!(out, "Agent:    {}", issue.agent_kind);
    if let Some(status) = view.agent_status {
        let _ = writeln!(out, "Status:   {status}");
    }
    if let Some(asks) = &view.agent_asks {
        let _ = writeln!(out, "Asks:     {asks}");
    }
    if let Some(report) = &issue.report {
        let age = format_age(unix_now().saturating_sub(report.at / 1000));
        let outdated = if view.report_outdated {
            ", before its latest prompt"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "Report:   {} {age} ago{outdated}: {}",
            report.outcome, report.text
        );
    }
    if let Some(session) = &view.agent_session {
        let _ = writeln!(out, "Session:  {session}");
    }
    let _ = writeln!(out, "Mode:     {}", issue.agent_mode);
    if let Some(ref model) = issue.model {
        let _ = writeln!(out, "Model:    {}", model);
    }
    if let Some(ref prompt) = issue.prompt {
        let _ = writeln!(out, "Prompt:   {}", prompt);
    }
    if let Some(ref wt) = issue.worktree {
        let _ = writeln!(out, "Worktree: {}", wt);
    }
    if !issue.linear_links.is_empty() {
        let ids: Vec<&str> = issue.linear_identifiers();
        let _ = writeln!(out, "Linear:   {}", ids.join(", "));
    }
    if !issue.linear_projects.is_empty() {
        let names: Vec<&str> = issue
            .linear_projects
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        let _ = writeln!(out, "Projects: {}", names.join(", "));
    }
    if !issue.github_pr_links.is_empty() {
        let nums: Vec<String> = issue
            .pr_numbers()
            .iter()
            .map(|n| format!("#{}", n))
            .collect();
        let _ = writeln!(out, "PR:       {}", nums.join(", "));
    }
    if let Some(number) = issue.github_stack {
        let _ = writeln!(out, "Stack:    #{number}");
    }
    if !issue.linked_issues.is_empty() {
        let _ = writeln!(out, "Linked:   {}", issue.linked_issues.join(", "));
    }

    Ok(out.trim_end().to_string())
}

pub fn attach_linear(
    project_root: &Path,
    issue_id: &str,
    link: crate::types::LinkedLinear,
) -> anyhow::Result<Issue> {
    with_issue(project_root, issue_id, |issue| {
        let existing = issue
            .linear_links
            .iter_mut()
            .find(|known| known.identifier == link.identifier);
        match existing {
            // Re-attaching fills in a link that was stored without its URL.
            Some(known) if known.url.is_empty() && !link.url.is_empty() => {
                known.id = link.id;
                known.url = link.url;
            }
            Some(_) => {}
            None => issue.linear_links.push(link),
        }
        Ok(issue.clone())
    })
}

pub fn attach_pr(project_root: &Path, issue_id: &str, pr_number: u32) -> anyhow::Result<Issue> {
    with_issue(project_root, issue_id, |issue| {
        // An orchestrator converted with work left in its worktree keeps it,
        // and that work can still end in a PR.
        if issue.kind == IssueKind::Orchestrator && issue.worktree.is_none() {
            anyhow::bail!(
                "Cannot attach a PR to '{}': orchestrator issues have no PR links",
                issue.id
            );
        }

        if !issue.has_pr_number(pr_number) {
            issue.github_pr_links.push(crate::types::LinkedGithubPr {
                number: pr_number,
                imported: false,
                import_source: None,
            });
        }
        Ok(issue.clone())
    })
}

pub fn detach_linear(
    project_root: &Path,
    issue_id: &str,
    linear_identifier: &str,
) -> anyhow::Result<Issue> {
    with_issue(project_root, issue_id, |issue| {
        let identifier = linear_identifier.to_uppercase();
        let before = issue.linear_links.len();
        issue.linear_links.retain(|l| l.identifier != identifier);
        if issue.linear_links.len() == before {
            anyhow::bail!("Issue '{}' has no Linear link '{}'", issue.id, identifier);
        }
        Ok(issue.clone())
    })
}

pub fn attach_linear_project(
    project_root: &Path,
    issue_id: &str,
    project: crate::types::LinkedLinearProject,
) -> anyhow::Result<Issue> {
    with_issue(project_root, issue_id, |issue| {
        if !issue.kind.links_linear_projects() {
            anyhow::bail!(
                "Cannot attach a Linear project to '{}': only orchestrator issues have project links",
                issue.id
            );
        }

        if !issue.linear_projects.iter().any(|p| p.id == project.id) {
            issue.linear_projects.push(project);
        }
        Ok(issue.clone())
    })
}

pub fn detach_linear_project(
    project_root: &Path,
    issue_id: &str,
    slug: &str,
) -> anyhow::Result<Issue> {
    with_issue(project_root, issue_id, |issue| {
        let before = issue.linear_projects.len();
        issue.linear_projects.retain(|p| p.slug != slug);
        if issue.linear_projects.len() == before {
            anyhow::bail!("Issue '{}' has no Linear project '{}'", issue.id, slug);
        }
        Ok(issue.clone())
    })
}

pub fn detach_pr(project_root: &Path, issue_id: &str, pr_number: u32) -> anyhow::Result<Issue> {
    with_issue(project_root, issue_id, |issue| {
        let before = issue.github_pr_links.len();
        issue.github_pr_links.retain(|l| l.number != pr_number);
        if issue.github_pr_links.len() == before {
            anyhow::bail!("Issue '{}' has no PR link #{}", issue.id, pr_number);
        }
        Ok(issue.clone())
    })
}

pub fn clear_linear(project_root: &Path, issue_id: &str) -> anyhow::Result<Issue> {
    with_issue(project_root, issue_id, |issue| {
        issue.linear_links.clear();
        Ok(issue.clone())
    })
}

pub fn clear_pr(project_root: &Path, issue_id: &str) -> anyhow::Result<Issue> {
    with_issue(project_root, issue_id, |issue| {
        issue.github_pr_links.clear();
        Ok(issue.clone())
    })
}

pub struct MoveIssuesReport {
    pub moved: Vec<Issue>,
    pub skipped: Vec<String>,
}

#[cfg(test)]
pub fn move_issue(project_root: &Path, issue_id: &str, column: Column) -> anyhow::Result<Issue> {
    let report = move_issues(project_root, &[issue_id.to_string()], None, column)?;
    report
        .moved
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Issue '{}' not found", issue_id))
}

pub fn move_issues(
    project_root: &Path,
    issue_ids: &[String],
    linked: Option<&str>,
    column: Column,
) -> anyhow::Result<MoveIssuesReport> {
    with_state(project_root, |state| {
        let mut targets: HashSet<String> = issue_ids.iter().map(|id| issue_id_key(id)).collect();
        let mut skipped = Vec::new();

        if let Some(anchor) = linked {
            if find_issue_index(&state.issues, anchor).is_ok() {
                targets.extend(linked_component(&state.issues, anchor));
            } else {
                skipped.push(anchor.to_string());
            }
        }

        let mut moved = Vec::new();
        for id in targets {
            let Ok(issue) = find_issue_mut(&mut state.issues, &id) else {
                skipped.push(id);
                continue;
            };
            issue.move_to_column(column, unix_now());
            moved.push(issue.clone());
        }

        Ok(MoveIssuesReport { moved, skipped })
    })
}

pub struct ArchiveReport {
    pub issue_id: String,
    pub title: String,
    pub session_name: String,
    pub session_killed: bool,
    pub worktree_removed: Option<String>,
    /// Exit code of a teardown script that failed but `--force` went past.
    pub teardown_failed: Option<i32>,
}

/// What [`archive_teardown`] did.
pub struct ArchiveTeardown {
    pub session_killed: bool,
    /// Exit code of a teardown script that failed but a forced removal went
    /// past.
    pub teardown_failed: Option<i32>,
}

/// The slow half of an archive, shared by `bork issue archive` and the TUI:
/// kill the issue's agent session, then save its plan, run the teardown
/// script and remove its worktree (`worktree::remove_worktree_in`). A safe
/// `removal` that stops short fails with a `worktree::ForceRequired` error.
///
/// Touches no state, so run it without the state lock, then apply
/// [`Issue::mark_archived`] to the stored issue.
pub fn archive_teardown(
    config: &AppConfig,
    issue: &Issue,
    removal: worktree::Removal,
) -> anyhow::Result<ArchiveTeardown> {
    let session_name = issue.session_name(&config.project_name);
    let session_killed = agent::terminate_session(&config.project_root, &session_name)?;
    let teardown_failed = match issue.worktree.as_deref() {
        Some(dir) => worktree::remove_worktree_in(config, &issue.id, dir, removal)?.teardown_failed,
        None => None,
    };
    Ok(ArchiveTeardown {
        session_killed,
        teardown_failed,
    })
}

/// Archive an issue: kill its agent session, run the teardown script, remove
/// its worktree, and move it to Done.
///
/// `force` lets the archive proceed past a failing teardown script and
/// discards uncommitted changes in the worktree.
pub fn archive_issue(
    project_root: &Path,
    issue_id: &str,
    force: bool,
) -> anyhow::Result<ArchiveReport> {
    let app_config = config::load_config_from(project_root);
    let state = config::load_state(project_root);
    let issue = find_issue(&state.issues, issue_id)?.clone();

    let removal = if force {
        worktree::Removal::Force
    } else {
        worktree::Removal::Safe
    };
    let teardown = archive_teardown(&app_config, &issue, removal)?;

    // Only now take the lock and load the state again, so the teardown script
    // and git removal don't block other writers or clobber their updates.
    with_state(project_root, |state| {
        if let Ok(saved) = find_issue_mut(&mut state.issues, &issue.id) {
            saved.mark_archived(unix_now());
        }
        Ok(())
    })?;
    worktree::empty_trash(project_root);

    Ok(ArchiveReport {
        session_name: issue.session_name(&app_config.project_name),
        session_killed: teardown.session_killed,
        worktree_removed: issue.worktree,
        teardown_failed: teardown.teardown_failed,
        issue_id: issue.id,
        title: issue.title,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_issue;
    use crate::types::LinkedLinear;
    use std::fs;
    use tempfile::TempDir;

    fn setup_project() -> TempDir {
        let dir = TempDir::new().unwrap();
        let bork_dir = dir.path().join(".bork");
        fs::create_dir_all(&bork_dir).unwrap();
        fs::write(
            bork_dir.join("config.toml"),
            "project_name = \"test\"\nagent_kind = \"opencode\"\n",
        )
        .unwrap();
        fs::write(bork_dir.join("state.json"), r#"{"issues":[]}"#).unwrap();
        dir
    }

    fn config_with_mode(agent_mode: Option<AgentMode>) -> config::AppConfig {
        config::AppConfig {
            agent_mode,
            ..config::AppConfig::default()
        }
    }

    #[test]
    fn default_mode_is_yolo_for_agents_that_support_it() {
        let config = config_with_mode(None);
        assert_eq!(
            default_agent_mode(&config, AgentKind::Claude),
            AgentMode::Yolo
        );
        assert_eq!(
            default_agent_mode(&config, AgentKind::Codex),
            AgentMode::Yolo
        );
    }

    #[test]
    fn default_mode_is_build_without_yolo_support() {
        let config = config_with_mode(None);
        assert_eq!(
            default_agent_mode(&config, AgentKind::OpenCode),
            AgentMode::Build
        );
    }

    #[test]
    fn default_mode_uses_configured_default_mode() {
        let config = config_with_mode(Some(AgentMode::Plan));
        assert_eq!(
            default_agent_mode(&config, AgentKind::Claude),
            AgentMode::Plan
        );
    }

    #[test]
    fn create_issue_defaults_to_yolo_without_configured_mode() {
        let dir = setup_project();
        let issue = create_issue(
            dir.path(),
            CreateOptions {
                title: "t".into(),
                column: None,
                agent_kind: Some(AgentKind::Claude),
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();
        assert_eq!(issue.agent_mode, AgentMode::Yolo);
    }

    #[test]
    fn next_id_empty() {
        assert_eq!(next_issue_id(&[], &[], "bork"), "bork-1");
    }

    #[test]
    fn next_id_increments() {
        let issues = vec![
            test_issue("bork-1", Column::Todo),
            test_issue("bork-3", Column::Todo),
        ];
        assert_eq!(next_issue_id(&issues, &[], "bork"), "bork-4");
    }

    #[test]
    fn next_id_ignores_non_matching_prefix() {
        let issues = vec![test_issue("vil-123", Column::Todo)];
        assert_eq!(next_issue_id(&issues, &[], "bork"), "bork-1");
    }

    #[test]
    fn next_id_after_skips_offset_slots() {
        let issues = vec![test_issue("bork-2", Column::Todo)];
        assert_eq!(next_issue_id_after(&issues, &[], "bork", 0), "bork-3");
        assert_eq!(next_issue_id_after(&issues, &[], "bork", 2), "bork-5");
    }

    #[test]
    fn concurrent_creates_get_distinct_ids_and_keep_every_issue() {
        const CREATORS: usize = 12;
        let dir = setup_project();
        let root = dir.path();
        let start = std::sync::Barrier::new(CREATORS);

        std::thread::scope(|scope| {
            for n in 0..CREATORS {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    create_issue(root, titled(format!("Creator {n}"))).unwrap();
                });
            }
        });

        let state = config::load_state(root);
        let ids: HashSet<&str> = state.issues.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(state.issues.len(), CREATORS);
        assert_eq!(ids.len(), CREATORS);
    }

    #[test]
    fn creates_racing_start_saves_keep_every_issue_and_launch() {
        const STARTERS: usize = 6;
        const CREATORS: usize = 6;
        let dir = setup_project();
        let root = dir.path();
        let started: Vec<Issue> = (0..STARTERS)
            .map(|n| create_issue(root, titled(format!("Started {n}"))).unwrap())
            .collect();
        let start = std::sync::Barrier::new(STARTERS + CREATORS);

        std::thread::scope(|scope| {
            for issue in &started {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let session = Some(format!("session-{}", issue.id));
                    record_start(root, issue, session, false, None).unwrap();
                });
            }
            for n in 0..CREATORS {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    create_issue(root, titled(format!("Creator {n}"))).unwrap();
                });
            }
        });

        let state = config::load_state(root);
        let ids: HashSet<&str> = state.issues.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(state.issues.len(), STARTERS + CREATORS);
        assert_eq!(ids.len(), STARTERS + CREATORS);
        for launched in &started {
            let saved = state.issues.iter().find(|i| i.id == launched.id).unwrap();
            assert_eq!(saved.column, Column::InProgress);
            assert_eq!(
                saved.current_session_id(),
                Some(format!("session-{}", launched.id).as_str())
            );
        }
    }

    #[test]
    fn concurrent_writers_keep_every_update() {
        const WRITERS: u32 = 12;
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1", "test-2"]);
        let start = std::sync::Barrier::new(WRITERS as usize * 2);

        std::thread::scope(|scope| {
            for n in 1..=WRITERS {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    attach_pr(root, "test-1", n).unwrap();
                });
                scope.spawn(move || {
                    start.wait();
                    let column = if n % 2 == 0 {
                        Column::InProgress
                    } else {
                        Column::CodeReview
                    };
                    move_issue(root, "test-2", column).unwrap();
                    attach_linear(root, "test-2", LinkedLinear::bare(&format!("ENG-{n}"))).unwrap();
                });
            }
        });

        let state = config::load_state(root);
        let mut prs = state.issues[0].pr_numbers();
        prs.sort_unstable();
        assert_eq!(prs, (1..=WRITERS).collect::<Vec<u32>>());
        assert_eq!(state.issues[1].linear_links.len(), WRITERS as usize);
        assert_ne!(state.issues[1].column, Column::Todo);
    }

    #[test]
    fn with_state_saves_a_change_and_returns_the_closures_value() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        let count = with_state(root, |state| {
            state.issues.push(test_issue("test-2", Column::Todo));
            Ok(state.issues.len())
        })
        .unwrap();

        assert_eq!(count, 2);
        assert_eq!(config::load_state(root).issues.len(), 2);
    }

    #[test]
    fn with_state_saves_nothing_when_the_closure_fails() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        let result: anyhow::Result<()> = with_state(root, |state| {
            state.issues.clear();
            anyhow::bail!("nope")
        });

        assert!(result.is_err());
        assert_eq!(config::load_state(root).issues.len(), 1);
    }

    #[test]
    fn with_state_leaves_the_file_alone_when_nothing_changed() {
        let dir = setup_project();
        let root = dir.path();
        let state_file = root.join(".bork/state.json");
        fs::write(&state_file, "not json").unwrap();

        // An unreadable file loads as an empty board; a no-op must not
        // replace it with that.
        let purged = purge_deleted(root, PurgeTarget::Expired).unwrap();

        assert!(purged.is_empty());
        assert_eq!(fs::read_to_string(&state_file).unwrap(), "not json");
    }

    #[test]
    fn with_issue_finds_the_issue_whatever_the_case() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        let id = with_issue(root, "TEST-1", |issue| {
            issue.title = "Renamed".into();
            Ok(issue.id.clone())
        })
        .unwrap();

        assert_eq!(id, "test-1");
        assert_eq!(config::load_state(root).issues[0].title, "Renamed");
    }

    #[test]
    fn move_finds_an_issue_whose_id_has_non_ascii_capitals() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["Øresund-1"]);

        let report = move_issues(root, &["Øresund-1".to_string()], None, Column::Done).unwrap();

        assert_eq!(report.moved.len(), 1);
        assert!(report.skipped.is_empty());
        assert_eq!(config::load_state(root).issues[0].column, Column::Done);
    }

    #[test]
    fn with_issue_fails_for_an_unknown_id() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        let err = with_issue(root, "test-9", |_| Ok(())).unwrap_err();

        assert_eq!(err.to_string(), "Issue 'test-9' not found");
    }

    #[test]
    fn a_nested_write_to_the_same_project_fails_instead_of_hanging() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1", "test-2"]);

        let err = with_state(root, |_| link_issues(root, "test-1", "test-2")).unwrap_err();

        assert!(err.to_string().contains("nested state write"), "{err}");
        // The failed call released its claim on the project.
        link_issues(root, "test-1", "test-2").unwrap();
    }

    #[test]
    fn record_start_links_the_started_issue_in_the_same_write() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1", "test-2"]);
        let started = config::load_state(root).issues.remove(1);

        let linked = record_start(root, &started, None, false, Some("TEST-1")).unwrap();
        assert_eq!(linked.as_deref(), Some("test-1"));
        let missing = record_start(root, &started, None, false, Some("other-7")).unwrap();
        assert_eq!(missing, None);

        let state = config::load_state(root);
        assert_eq!(state.issues[0].linked_issues, ["test-2"]);
        assert_eq!(state.issues[1].linked_issues, ["test-1"]);
        assert_eq!(state.issues[1].column, Column::InProgress);
    }

    #[test]
    fn set_linked_adds_and_removes_both_sides() {
        let mut issues = vec![
            test_issue("test-1", Column::Todo),
            test_issue("test-2", Column::Todo),
            test_issue("test-3", Column::Todo),
        ];
        set_linked(&mut issues, "test-1", "test-3", true).unwrap();

        let ids = set_linked(&mut issues, "TEST-1", "Test-2", true).unwrap();
        assert_eq!(ids, ("test-1".to_string(), "test-2".to_string()));
        set_linked(&mut issues, "test-2", "test-1", true).unwrap();
        assert_eq!(issues[0].linked_issues, ["test-3", "test-2"]);
        assert_eq!(issues[1].linked_issues, ["test-1"]);

        set_linked(&mut issues, "TEST-2", "test-1", false).unwrap();
        assert_eq!(issues[0].linked_issues, ["test-3"]);
        assert!(issues[1].linked_issues.is_empty());
        assert_eq!(issues[2].linked_issues, ["test-1"]);
    }

    #[test]
    fn set_linked_rejects_a_self_link_and_a_missing_issue() {
        let mut issues = vec![test_issue("test-1", Column::Todo)];

        let own = set_linked(&mut issues, "test-1", "TEST-1", true).unwrap_err();
        assert_eq!(own.to_string(), "Cannot link an issue to itself");
        let missing = set_linked(&mut issues, "test-1", "test-2", true).unwrap_err();
        assert_eq!(missing.to_string(), "Issue 'test-2' not found");
        assert!(issues[0].linked_issues.is_empty());
    }

    fn titled(title: String) -> CreateOptions {
        CreateOptions {
            title,
            column: None,
            agent_kind: None,
            agent_mode: None,
            prompt: None,
            model: None,
            kind: None,
        }
    }

    #[test]
    fn list_table_handles_non_ascii_titles() {
        // Regression: byte-slice truncation panicked on multi-byte UTF-8.
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Fix résumé parsing — naïve solution breaks on émojis 🎉🎉🎉🎉🎉🎉🎉".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let output = list_issues(
            root,
            &ListOptions {
                column: None,
                json: false,
                linked: None,
            },
        )
        .unwrap();
        assert!(output.contains("test-1"));
    }

    #[test]
    fn create_and_list() {
        let dir = setup_project();
        let root = dir.path();

        let issue = create_issue(
            root,
            CreateOptions {
                title: "Test issue".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: Some("Do the thing".into()),
                model: None,
                kind: None,
            },
        )
        .unwrap();

        assert_eq!(issue.id, "test-1");
        assert_eq!(issue.title, "Test issue");
        assert_eq!(issue.column, Column::Todo);
        assert_eq!(issue.prompt, Some("Do the thing".into()));

        let output = list_issues(
            root,
            &ListOptions {
                column: None,
                json: false,
                linked: None,
            },
        )
        .unwrap();
        assert!(output.contains("test-1"));
        assert!(output.contains("Test issue"));
    }

    #[test]
    fn create_in_done_sets_done_at() {
        let dir = setup_project();

        let issue = create_issue(
            dir.path(),
            CreateOptions {
                title: "Done issue".into(),
                column: Some(Column::Done),
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        assert!(issue.done_at.is_some());
    }

    #[test]
    fn update_fields() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Original".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let updated = update_issue(
            root,
            "test-1",
            UpdateOptions {
                session: None,
                title: Some("Updated title".into()),
                column: Some(Column::InProgress),
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        assert_eq!(updated.title, "Updated title");
        assert_eq!(updated.column, Column::InProgress);
    }

    #[test]
    fn update_to_done_sets_done_at() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Move me".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let updated = update_issue(
            root,
            "test-1",
            UpdateOptions {
                session: None,
                title: None,
                column: Some(Column::Done),
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        assert!(updated.done_at.is_some());
    }

    #[test]
    fn update_from_done_clears_done_at() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Done then not".into(),
                column: Some(Column::Done),
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let updated = update_issue(
            root,
            "test-1",
            UpdateOptions {
                session: None,
                title: None,
                column: Some(Column::Todo),
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        assert!(updated.done_at.is_none());
    }

    #[test]
    fn update_kind_to_orchestrator_keeps_the_session_and_unfinished_work() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Convert me".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        // Simulate an issue that already ran: worktree, session, and a PR link.
        let mut state = config::load_state(root);
        state.issues[0].worktree = Some("test-1-convert-me".into());
        let agent = state.issues[0].agent_kind;
        state.issues[0].sessions.insert(agent, "ses_abc".into());
        state.issues[0]
            .github_pr_links
            .push(crate::types::LinkedGithubPr {
                number: 42,
                imported: false,
                import_source: None,
            });
        config::save_state(&state, root).unwrap();

        let updated = update_issue(
            root,
            "test-1",
            UpdateOptions {
                title: None,
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: Some(IssueKind::Orchestrator),
                session: None,
            },
        )
        .unwrap();

        assert_eq!(updated.kind, IssueKind::Orchestrator);
        assert_eq!(updated.current_session_id(), Some("ses_abc"));
        assert!(updated.kind_brief_pending);
        // The PR means the worktree is still in use.
        assert_eq!(updated.worktree.as_deref(), Some("test-1-convert-me"));
        assert_eq!(updated.github_pr_links.len(), 1);
    }

    fn create_claude_with_model(root: &Path) -> Issue {
        create_issue(
            root,
            CreateOptions {
                title: "Review".into(),
                agent_kind: Some(AgentKind::Claude),
                model: Some("sonnet".into()),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn create_stores_model() {
        let dir = setup_project();
        let issue = create_claude_with_model(dir.path());
        assert_eq!(issue.model.as_deref(), Some("sonnet"));
        let state = config::load_state(dir.path());
        assert_eq!(state.issues[0].model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn create_rejects_model_for_unsupported_agent() {
        // opencode has no --model flag. An explicit --agent is kept even when
        // that agent isn't installed.
        let dir = setup_project();
        let err = create_issue(
            dir.path(),
            CreateOptions {
                title: "Nope".into(),
                agent_kind: Some(AgentKind::OpenCode),
                model: Some("sonnet".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("opencode doesn't support --model"));
        assert!(config::load_state(dir.path()).issues.is_empty());
    }

    #[test]
    fn create_rejects_blank_or_flag_like_model() {
        let dir = setup_project();
        for model in ["", "  ", "--dangerously-skip-permissions"] {
            let result = create_issue(
                dir.path(),
                CreateOptions {
                    title: "Nope".into(),
                    agent_kind: Some(AgentKind::Claude),
                    model: Some(model.into()),
                    ..Default::default()
                },
            );
            assert!(result.is_err(), "{model:?} was accepted");
        }
    }

    #[test]
    fn update_sets_and_clears_model() {
        let dir = setup_project();
        let root = dir.path();
        create_claude_with_model(root);

        let set = |model: &str| {
            update_issue(
                root,
                "test-1",
                UpdateOptions {
                    model: Some(model.into()),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        assert_eq!(set("opus").model.as_deref(), Some("opus"));
        assert_eq!(set("").model, None);
    }

    #[test]
    fn update_agent_clears_model_unless_given() {
        let dir = setup_project();
        let root = dir.path();
        create_claude_with_model(root);

        let switched = update_issue(
            root,
            "test-1",
            UpdateOptions {
                agent_kind: Some(AgentKind::Codex),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(switched.model, None);

        let both = update_issue(
            root,
            "test-1",
            UpdateOptions {
                agent_kind: Some(AgentKind::Claude),
                model: Some("haiku".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(both.agent_kind, AgentKind::Claude);
        assert_eq!(both.model.as_deref(), Some("haiku"));
    }

    #[test]
    fn update_rejects_model_for_unsupported_agent() {
        let dir = setup_project();
        let root = dir.path();
        create_claude_with_model(root);

        let result = update_issue(
            root,
            "test-1",
            UpdateOptions {
                agent_kind: Some(AgentKind::OpenCode),
                model: Some("sonnet".into()),
                ..Default::default()
            },
        );
        assert!(result.is_err());
        // Nothing was saved: still claude on sonnet.
        let issue = &config::load_state(root).issues[0];
        assert_eq!(issue.agent_kind, AgentKind::Claude);
        assert_eq!(issue.model.as_deref(), Some("sonnet"));
    }

    fn issue_without_session(root: &Path, agent: AgentKind) -> Issue {
        create_issue(
            root,
            CreateOptions {
                title: "Launch by hand".into(),
                agent_kind: Some(agent),
                ..Default::default()
            },
        )
        .unwrap();
        config::load_state(root).issues.remove(0)
    }

    fn issue_with_session(root: &Path, agent: AgentKind, sid: &str) -> Issue {
        issue_without_session(root, agent);
        edit_stored_issue(root, |issue| {
            issue.sessions.insert(agent, sid.into());
        });
        config::load_state(root).issues.remove(0)
    }

    /// Change the stored issue after the launch took its snapshot.
    fn edit_stored_issue(root: &Path, edit: impl FnOnce(&mut Issue)) {
        let mut state = config::load_state(root);
        edit(&mut state.issues[0]);
        config::save_state(&state, root).unwrap();
    }

    #[test]
    fn record_launch_drops_a_lost_session_with_no_new_id() {
        let dir = setup_project();
        let root = dir.path();
        let launched = issue_with_session(root, AgentKind::OpenCode, "ses_dead");

        record_launch(root, &launched, None, false, true).unwrap();
        assert_eq!(
            config::load_state(root).issues[0].current_session_id(),
            None
        );
    }

    #[test]
    fn record_launch_keeps_a_session_stored_after_the_launch_began() {
        let dir = setup_project();
        let root = dir.path();
        let launched = issue_with_session(root, AgentKind::OpenCode, "ses_dead");

        edit_stored_issue(root, |issue| {
            issue
                .sessions
                .insert(AgentKind::OpenCode, "ses_newer".into());
        });

        record_launch(root, &launched, None, false, true).unwrap();
        assert_eq!(
            config::load_state(root).issues[0].current_session_id(),
            Some("ses_newer")
        );
    }

    #[test]
    fn record_launch_keeps_a_live_session_with_no_new_id() {
        let dir = setup_project();
        let root = dir.path();
        let launched = issue_with_session(root, AgentKind::OpenCode, "ses_live");

        record_launch(root, &launched, None, false, false).unwrap();
        assert_eq!(
            config::load_state(root).issues[0].current_session_id(),
            Some("ses_live")
        );
    }

    #[test]
    fn record_launch_replaces_a_lost_session_with_the_new_id() {
        let dir = setup_project();
        let root = dir.path();
        let launched = issue_with_session(root, AgentKind::Claude, "dead-uuid");

        record_launch(root, &launched, Some("new-uuid".into()), false, true).unwrap();
        assert_eq!(
            config::load_state(root).issues[0].current_session_id(),
            Some("new-uuid")
        );
    }

    #[test]
    fn record_launch_keeps_other_agents_sessions() {
        let dir = setup_project();
        let root = dir.path();
        let launched = issue_with_session(root, AgentKind::OpenCode, "ses_dead");
        edit_stored_issue(root, |issue| {
            issue.sessions.insert(AgentKind::Claude, "uuid-1".into());
        });

        record_launch(root, &launched, None, false, true).unwrap();
        let sessions = &config::load_state(root).issues[0].sessions;
        assert!(!sessions.contains_key(&AgentKind::OpenCode));
        assert_eq!(
            sessions.get(&AgentKind::Claude).map(String::as_str),
            Some("uuid-1")
        );
    }

    // Issues with a stored session load with `setup_ran` already set (legacy
    // migration), so the `setup_ran` tests start from an issue without one.

    #[test]
    fn record_launch_marks_setup_ran_without_a_session_id() {
        let dir = setup_project();
        let root = dir.path();
        let launched = issue_without_session(root, AgentKind::OpenCode);
        assert!(!launched.setup_ran);

        record_launch(root, &launched, None, true, false).unwrap();
        let issue = &config::load_state(root).issues[0];
        assert!(issue.setup_ran);
        assert!(issue.sessions.is_empty());
    }

    #[test]
    fn record_launch_ignores_a_launch_from_before_a_kind_change() {
        let dir = setup_project();
        let root = dir.path();
        let launched = issue_without_session(root, AgentKind::OpenCode);
        edit_stored_issue(root, |issue| issue.kind = IssueKind::NonAgentic);

        record_launch(root, &launched, Some("ses_new".into()), true, false).unwrap();
        let issue = &config::load_state(root).issues[0];
        assert!(!issue.setup_ran);
        assert!(issue.sessions.is_empty());
    }

    #[test]
    fn record_launch_after_an_agent_change_keeps_setup_ran_only() {
        let dir = setup_project();
        let root = dir.path();
        let launched = issue_without_session(root, AgentKind::OpenCode);
        edit_stored_issue(root, |issue| issue.agent_kind = AgentKind::Claude);

        record_launch(root, &launched, Some("ses_new".into()), true, false).unwrap();
        let issue = &config::load_state(root).issues[0];
        assert!(issue.setup_ran);
        assert!(issue.sessions.is_empty());
    }

    #[test]
    fn record_launch_after_an_agent_change_keeps_the_lost_session() {
        let dir = setup_project();
        let root = dir.path();
        let launched = issue_with_session(root, AgentKind::OpenCode, "ses_dead");
        edit_stored_issue(root, |issue| issue.agent_kind = AgentKind::Claude);

        record_launch(root, &launched, None, false, true).unwrap();
        assert_eq!(
            config::load_state(root).issues[0]
                .sessions
                .get(&AgentKind::OpenCode)
                .map(String::as_str),
            Some("ses_dead")
        );
    }

    #[test]
    fn reset_session_forgets_only_the_chosen_agent() {
        let dir = setup_project();
        let root = dir.path();
        create_issue(
            root,
            CreateOptions {
                title: "Lost session".into(),
                agent_kind: Some(AgentKind::OpenCode),
                ..Default::default()
            },
        )
        .unwrap();

        let mut state = config::load_state(root);
        state.issues[0]
            .sessions
            .insert(AgentKind::OpenCode, "ses_abc".into());
        state.issues[0]
            .sessions
            .insert(AgentKind::Claude, "uuid-1".into());
        config::save_state(&state, root).unwrap();

        let reset = reset_session(root, "test-1", None).unwrap();
        assert_eq!(reset.agent, AgentKind::OpenCode);
        assert!(reset.removed);

        let sessions = &config::load_state(root).issues[0].sessions;
        assert!(!sessions.contains_key(&AgentKind::OpenCode));
        assert_eq!(
            sessions.get(&AgentKind::Claude).map(String::as_str),
            Some("uuid-1")
        );

        let again = reset_session(root, "test-1", Some(AgentKind::Codex)).unwrap();
        assert!(!again.removed);
    }

    #[test]
    fn update_session_attaches_to_the_current_agent() {
        let dir = setup_project();
        let root = dir.path();
        issue_with_session(root, AgentKind::OpenCode, "ses_old");
        edit_stored_issue(root, |issue| {
            issue.sessions.insert(AgentKind::Claude, "uuid-1".into());
        });

        let updated = update_issue(
            root,
            "test-1",
            UpdateOptions {
                session: Some(" ses_recovered ".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let stored = &config::load_state(root).issues[0];
        assert_eq!(stored.current_session_id(), Some("ses_recovered"));
        assert_eq!(
            stored.sessions.get(&AgentKind::Claude).map(String::as_str),
            Some("uuid-1")
        );
        assert_eq!(updated.current_session_id(), Some("ses_recovered"));
    }

    #[test]
    fn update_session_keeps_setup_pending_for_a_fresh_worktree() {
        let dir = setup_project();
        let root = dir.path();
        issue_without_session(root, AgentKind::OpenCode);
        edit_stored_issue(root, |issue| issue.worktree = Some("test-1-fresh".into()));

        update_issue(
            root,
            "test-1",
            UpdateOptions {
                session: Some("ses_recovered".into()),
                ..Default::default()
            },
        )
        .unwrap();

        // Reloading must not treat the attached session as proof setup ran.
        assert!(!config::load_state(root).issues[0].setup_ran);
    }

    #[test]
    fn update_session_with_agent_attaches_to_the_new_agent() {
        let dir = setup_project();
        let root = dir.path();
        issue_with_session(root, AgentKind::Claude, "uuid-1");

        update_issue(
            root,
            "test-1",
            UpdateOptions {
                agent_kind: Some(AgentKind::OpenCode),
                session: Some("ses_recovered".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let sessions = &config::load_state(root).issues[0].sessions;
        assert_eq!(
            sessions.get(&AgentKind::OpenCode).map(String::as_str),
            Some("ses_recovered")
        );
        assert_eq!(
            sessions.get(&AgentKind::Claude).map(String::as_str),
            Some("uuid-1")
        );
    }

    #[test]
    fn update_session_survives_a_kind_change_that_clears_sessions() {
        let dir = setup_project();
        let root = dir.path();
        issue_with_session(root, AgentKind::OpenCode, "ses_old");

        update_issue(
            root,
            "test-1",
            UpdateOptions {
                kind: Some(IssueKind::Orchestrator),
                session: Some("ses_orch".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let stored = &config::load_state(root).issues[0];
        assert_eq!(stored.kind, IssueKind::Orchestrator);
        assert_eq!(stored.current_session_id(), Some("ses_orch"));
    }

    #[test]
    fn update_session_rejects_a_todo_issue_and_saves_nothing() {
        let dir = setup_project();
        let root = dir.path();
        issue_without_session(root, AgentKind::OpenCode);
        edit_stored_issue(root, |issue| issue.kind = IssueKind::NonAgentic);

        let err = update_issue(
            root,
            "test-1",
            UpdateOptions {
                title: Some("Renamed".into()),
                session: Some("ses_x".into()),
                ..Default::default()
            },
        )
        .unwrap_err();

        assert!(err.to_string().contains("only agentic issues"));
        let stored = &config::load_state(root).issues[0];
        assert!(stored.sessions.is_empty());
        assert_eq!(stored.title, "Launch by hand");
    }

    #[test]
    fn update_session_rejects_switching_to_todo_in_the_same_update() {
        let dir = setup_project();
        let root = dir.path();
        issue_without_session(root, AgentKind::OpenCode);

        let result = update_issue(
            root,
            "test-1",
            UpdateOptions {
                kind: Some(IssueKind::NonAgentic),
                session: Some("ses_x".into()),
                ..Default::default()
            },
        );

        assert!(result.is_err());
        let stored = &config::load_state(root).issues[0];
        assert_eq!(stored.kind, IssueKind::Agentic);
        assert!(stored.sessions.is_empty());
    }

    #[test]
    fn update_session_rejects_an_empty_id() {
        let dir = setup_project();
        let root = dir.path();
        issue_with_session(root, AgentKind::OpenCode, "ses_old");

        let err = update_issue(
            root,
            "test-1",
            UpdateOptions {
                session: Some("  ".into()),
                ..Default::default()
            },
        )
        .unwrap_err();

        assert!(err.to_string().contains("reset-session"));
        assert_eq!(
            config::load_state(root).issues[0].current_session_id(),
            Some("ses_old")
        );
    }

    #[test]
    fn attach_session_rejects_a_session_the_agent_does_not_have() {
        let mut issue = Issue::new("test-1", "Recreated", Column::Todo, AgentKind::Claude);

        let err = attach_session(&mut issue, "uuid-gone".into(), |_, _| false).unwrap_err();

        assert!(err.to_string().contains("uuid-gone"));
        assert!(issue.sessions.is_empty());
    }

    #[test]
    fn attach_session_checks_the_issues_agent() {
        let mut issue = Issue::new("test-1", "Recreated", Column::Todo, AgentKind::Claude);

        let kills = attach_session(&mut issue, "uuid-1".into(), |agent, sid| {
            agent == AgentKind::Claude && sid == "uuid-1"
        })
        .unwrap();

        assert!(kills);
        assert_eq!(issue.current_session_id(), Some("uuid-1"));
    }

    #[test]
    fn update_agent_keeps_stored_sessions() {
        let dir = setup_project();
        let root = dir.path();
        create_issue(
            root,
            CreateOptions {
                title: "Switch me".into(),
                agent_kind: Some(AgentKind::OpenCode),
                ..Default::default()
            },
        )
        .unwrap();

        let mut state = config::load_state(root);
        state.issues[0]
            .sessions
            .insert(AgentKind::OpenCode, "ses_abc".into());
        config::save_state(&state, root).unwrap();

        let updated = update_issue(
            root,
            "test-1",
            UpdateOptions {
                agent_kind: Some(AgentKind::Claude),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(updated.agent_kind, AgentKind::Claude);
        // The old agent's session survives the switch and resumes on switch-back.
        assert_eq!(
            updated
                .sessions
                .get(&AgentKind::OpenCode)
                .map(String::as_str),
            Some("ses_abc")
        );
        // The new agent has no session yet, so the next launch starts fresh.
        assert_eq!(updated.current_session_id(), None);
    }

    #[test]
    fn attach_pr_accepts_an_orchestrator_that_kept_its_worktree() {
        let dir = setup_project();
        let root = dir.path();
        create_issue(
            root,
            CreateOptions {
                title: "Converted".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: Some(IssueKind::Orchestrator),
            },
        )
        .unwrap();
        let mut state = config::load_state(root);
        state.issues[0].worktree = Some("test-1-converted".into());
        config::save_state(&state, root).unwrap();

        let issue = attach_pr(root, "test-1", 42).unwrap();
        assert_eq!(issue.pr_numbers(), vec![42]);
    }

    #[test]
    fn attach_pr_rejects_orchestrator_issue() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Coordinate".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: Some(IssueKind::Orchestrator),
            },
        )
        .unwrap();

        let result = attach_pr(root, "test-1", 42);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("orchestrator"));

        let state = config::load_state(root);
        assert!(state.issues[0].github_pr_links.is_empty());
    }

    #[test]
    fn delete_removes_issue() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Delete me".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let status_dir = config::agent_status_dir(root);
        fs::create_dir_all(&status_dir).unwrap();
        let status_file = status_dir.join("test-test-1.json");
        let prompt_file = status_dir.join("prompt-test-test-1.txt");
        fs::write(&status_file, "{}").unwrap();
        fs::write(&prompt_file, "prompt").unwrap();

        let deleted = delete_issue(root, "test-1").unwrap();
        assert_eq!(deleted.title, "Delete me");
        assert!(!status_file.exists());
        assert!(!prompt_file.exists());

        let output = list_issues(
            root,
            &ListOptions {
                column: None,
                json: false,
                linked: None,
            },
        )
        .unwrap();
        assert_eq!(output, "No issues found.");
    }

    #[test]
    fn delete_and_archive_keep_the_saved_plans_until_purge() {
        let dir = setup_project();
        let root = dir.path();
        crate::issue_plan::plan_fixtures::enable_backups(root);
        for title in ["Delete me", "Archive me"] {
            create_issue(
                root,
                CreateOptions {
                    title: title.into(),
                    column: None,
                    agent_kind: None,
                    agent_mode: None,
                    prompt: None,
                    model: None,
                    kind: None,
                },
            )
            .unwrap();
        }
        for id in ["test-1", "test-2"] {
            fs::create_dir_all(root.join("plans").join(id)).unwrap();
            fs::write(root.join("plans").join(id).join("planning.md"), id).unwrap();
        }

        delete_issue(root, "test-1").unwrap();
        archive_issue(root, "test-2", false).unwrap();
        assert!(root.join("plans/test-1/planning.md").exists());
        assert!(root.join("plans/test-2/planning.md").exists());

        let purged = purge_deleted(root, PurgeTarget::One("test-1")).unwrap();
        assert_eq!(purged[0].issue.id, "test-1");
        assert!(!root.join("plans/test-1").exists());
        assert!(root.join("plans/test-2/planning.md").exists());
    }

    fn create_titled(root: &Path, title: &str) -> Issue {
        create_issue(
            root,
            CreateOptions {
                title: title.into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn restore_after_delete_brings_back_the_issue_and_both_sides_of_links() {
        let dir = setup_project();
        let root = dir.path();
        for title in ["Orchestrator", "Sub one", "Sub two"] {
            create_titled(root, title);
        }
        link_issues(root, "test-1", "test-2").unwrap();
        link_issues(root, "test-1", "test-3").unwrap();
        let before = config::load_state(root).issues[0].clone();

        delete_issue(root, "test-1").unwrap();
        let state = config::load_state(root);
        assert!(state.issues.iter().all(|i| i.linked_issues.is_empty()));
        assert_eq!(state.deleted_issues[0].issue, before);

        let restored = restore_issue(root, "TEST-1").unwrap();
        assert_eq!(restored, before);
        let state = config::load_state(root);
        assert!(state.deleted_issues.is_empty());
        assert_eq!(state.issues.len(), 3);
        for id in ["test-2", "test-3"] {
            let other = state.issues.iter().find(|i| i.id == id).unwrap();
            assert_eq!(other.linked_issues, vec!["test-1".to_string()]);
        }
    }

    #[test]
    fn restore_keeps_links_between_deleted_issues_in_either_order() {
        for restore_order in [["test-1", "test-2"], ["test-2", "test-1"]] {
            let dir = setup_project();
            let root = dir.path();
            create_titled(root, "A");
            create_titled(root, "B");
            link_issues(root, "test-1", "test-2").unwrap();
            delete_issue(root, "test-1").unwrap();
            delete_issue(root, "test-2").unwrap();

            for id in restore_order {
                restore_issue(root, id).unwrap();
            }
            let state = config::load_state(root);
            let links = |id: &str| {
                let issue = state.issues.iter().find(|i| i.id == id).unwrap();
                issue.linked_issues.clone()
            };
            assert_eq!(
                links("test-1"),
                vec!["test-2".to_string()],
                "{restore_order:?}"
            );
            assert_eq!(
                links("test-2"),
                vec!["test-1".to_string()],
                "{restore_order:?}"
            );
        }
    }

    #[test]
    fn restore_drops_links_to_issues_that_are_gone() {
        let dir = setup_project();
        let root = dir.path();
        for title in ["A", "B", "C"] {
            create_titled(root, title);
        }
        link_issues(root, "test-1", "test-2").unwrap();
        link_issues(root, "test-1", "test-3").unwrap();
        delete_issue(root, "test-1").unwrap();
        delete_issue(root, "test-3").unwrap();
        purge_deleted(root, PurgeTarget::One("test-3")).unwrap();

        let restored = restore_issue(root, "test-1").unwrap();
        assert_eq!(restored.linked_issues, vec!["test-2".to_string()]);
    }

    #[test]
    fn restore_fails_for_an_unknown_id() {
        let dir = setup_project();
        assert!(restore_issue(dir.path(), "test-9").is_err());
    }

    #[test]
    fn restore_refuses_an_id_already_on_the_board() {
        let mut issues = vec![test_issue("bork-1", Column::Todo)];
        let mut deleted = vec![DeletedIssue {
            issue: test_issue("bork-1", Column::Done),
            deleted_at: 5,
        }];
        assert!(restore_deleted(&mut issues, &mut deleted, "bork-1", None).is_err());
        assert_eq!(deleted.len(), 1);
    }

    #[test]
    fn new_issue_never_takes_a_deleted_issues_id() {
        let dir = setup_project();
        let root = dir.path();
        create_titled(root, "A");
        create_titled(root, "B");
        delete_issue(root, "test-2").unwrap();
        assert_eq!(create_titled(root, "C").id, "test-3");
    }

    #[test]
    fn take_expired_keeps_entries_inside_the_window() {
        let day = 86_400;
        let entry = |id: &str, deleted_at: u64| DeletedIssue {
            issue: test_issue(id, Column::Todo),
            deleted_at,
        };
        let now = 100 * day;
        let mut deleted = vec![entry("old", now - 31 * day), entry("new", now - 29 * day)];
        let expired = take_expired(&mut deleted, now, 30);
        assert_eq!(expired[0].issue.id, "old");
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0].issue.id, "new");
    }

    #[test]
    fn purge_all_and_expired() {
        let dir = setup_project();
        let root = dir.path();
        create_titled(root, "A");
        create_titled(root, "B");
        delete_issue(root, "test-1").unwrap();
        delete_issue(root, "test-2").unwrap();

        assert!(purge_deleted(root, PurgeTarget::Expired)
            .unwrap()
            .is_empty());
        fs::write(
            root.join(".bork/config.toml"),
            "project_name = \"test\"\nkeep_deleted_days = 0\n",
        )
        .unwrap();
        assert_eq!(purge_deleted(root, PurgeTarget::Expired).unwrap().len(), 2);

        let c = create_titled(root, "C");
        delete_issue(root, &c.id).unwrap();
        assert_eq!(purge_deleted(root, PurgeTarget::All).unwrap().len(), 1);
        assert!(config::load_state(root).deleted_issues.is_empty());
    }

    #[test]
    fn list_deleted_shows_restorable_issues() {
        let dir = setup_project();
        let root = dir.path();
        assert_eq!(list_deleted(root, false).unwrap(), "No deleted issues.");
        create_titled(root, "Goalie duty");
        delete_issue(root, "test-1").unwrap();

        let table = list_deleted(root, false).unwrap();
        assert!(table.starts_with("ID"));
        assert!(table.contains("test-1  Goalie duty"));
        let json: serde_json::Value =
            serde_json::from_str(&list_deleted(root, true).unwrap()).unwrap();
        assert_eq!(json[0]["issue"]["id"], "test-1");
        assert!(json[0]["deleted_at"].as_u64().is_some());
    }

    #[test]
    fn delete_nonexistent_fails() {
        let dir = setup_project();
        assert!(delete_issue(dir.path(), "nope-99").is_err());
    }

    #[test]
    fn show_human_readable() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Show me".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: Some("A prompt".into()),
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let output = show_issue(root, "test-1", false).unwrap();
        assert!(output.contains("ID:       test-1"));
        assert!(output.contains("Title:    Show me"));
        assert!(output.contains("Prompt:   A prompt"));
    }

    #[test]
    fn show_json() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "JSON me".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let output = show_issue(root, "test-1", true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["id"], "test-1");
        assert_eq!(parsed["title"], "JSON me");
        assert_eq!(parsed["agent_status"], "Stopped");
        assert!(parsed.get("agent_session").is_none());
    }

    #[test]
    fn list_filter_by_column() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Todo issue".into(),
                column: Some(Column::Todo),
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();
        create_issue(
            root,
            CreateOptions {
                title: "InProgress issue".into(),
                column: Some(Column::InProgress),
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let output = list_issues(
            root,
            &ListOptions {
                column: Some(Column::Todo),
                json: false,
                linked: None,
            },
        )
        .unwrap();
        assert!(output.contains("Todo issue"));
        assert!(!output.contains("InProgress issue"));
    }

    #[test]
    fn list_json() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "JSON list".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let output = list_issues(
            root,
            &ListOptions {
                column: None,
                json: true,
                linked: None,
            },
        )
        .unwrap();
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["id"], "test-1");
    }

    #[test]
    fn attach_linear_sets_identifier() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Link to Linear".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let updated = attach_linear(root, "test-1", LinkedLinear::bare("vil-456")).unwrap();
        assert_eq!(updated.linear_links.len(), 1);
        assert_eq!(updated.linear_links[0].identifier, "VIL-456");
    }

    #[test]
    fn attach_linear_again_fills_in_a_missing_url() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);
        attach_linear(root, "test-1", LinkedLinear::bare("VIL-456")).unwrap();

        let found = LinkedLinear {
            id: "uuid".into(),
            url: "https://linear.app/acme/issue/VIL-456/title".into(),
            ..LinkedLinear::bare("VIL-456")
        };
        let updated = attach_linear(root, "test-1", found.clone()).unwrap();

        assert_eq!(updated.linear_links, vec![found]);
    }

    #[test]
    fn attach_pr_sets_number() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Link to PR".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let updated = attach_pr(root, "test-1", 42).unwrap();
        assert_eq!(updated.github_pr_links.len(), 1);
        assert_eq!(updated.github_pr_links[0].number, 42);
    }

    /// Rex's palette (`rex_board.lua`) reads these keys from
    /// `bork issue list --json`.
    #[test]
    fn list_json_keeps_the_keys_the_rex_palette_reads() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Palette card".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();
        attach_pr(root, "test-1", 42).unwrap();

        let output = list_issues(
            root,
            &ListOptions {
                column: None,
                json: true,
                linked: None,
            },
        )
        .unwrap();
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&output).unwrap();
        let card = &parsed[0];
        assert_eq!(card["id"], "test-1");
        assert_eq!(card["title"], "Palette card");
        assert!(card["column"].is_string());
        assert_eq!(card["github_pr_links"][0]["number"], 42);
    }

    #[test]
    fn update_nonexistent_fails() {
        let dir = setup_project();
        let result = update_issue(
            dir.path(),
            "nope-1",
            UpdateOptions {
                session: None,
                title: Some("X".into()),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        );
        assert!(result.is_err());
    }

    #[test]
    fn case_insensitive_lookup() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Case test".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        assert!(show_issue(root, "TEST-1", false).is_ok());
    }

    #[test]
    fn archive_without_worktree_moves_to_done() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Archive me".into(),
                column: Some(Column::InProgress),
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let report = archive_issue(root, "test-1", false).unwrap();
        assert_eq!(report.issue_id, "test-1");
        assert_eq!(report.title, "Archive me");
        assert!(report.worktree_removed.is_none());

        let state = config::load_state(root);
        let issue = state.issues.iter().find(|i| i.id == "test-1").unwrap();
        assert_eq!(issue.column, Column::Done);
        assert!(issue.done_at.is_some());
        assert!(issue.worktree.is_none());
    }

    #[test]
    fn archive_orchestrator_issue_moves_to_done() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Coordinate".into(),
                column: Some(Column::InProgress),
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: Some(IssueKind::Orchestrator),
            },
        )
        .unwrap();

        let report = archive_issue(root, "test-1", false).unwrap();
        assert!(report.worktree_removed.is_none());

        let state = config::load_state(root);
        let issue = state.issues.iter().find(|i| i.id == "test-1").unwrap();
        assert_eq!(issue.column, Column::Done);
        assert_eq!(issue.kind, IssueKind::Orchestrator);
    }

    #[test]
    fn archive_nonexistent_fails() {
        let dir = setup_project();
        assert!(archive_issue(dir.path(), "nope-99", false).is_err());
    }

    #[test]
    fn archive_is_case_insensitive() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Case test".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        assert!(archive_issue(root, "TEST-1", false).is_ok());
    }

    #[test]
    fn move_issue_changes_column() {
        let dir = setup_project();
        let root = dir.path();

        create_issue(
            root,
            CreateOptions {
                title: "Move me".into(),
                column: None,
                agent_kind: None,
                agent_mode: None,
                prompt: None,
                model: None,
                kind: None,
            },
        )
        .unwrap();

        let moved = move_issue(root, "test-1", Column::CodeReview).unwrap();
        assert_eq!(moved.column, Column::CodeReview);
    }

    fn seed_issues(root: &Path, ids: &[&str]) {
        let issues = ids.iter().map(|id| test_issue(id, Column::Todo)).collect();
        config::save_state(
            &config::AppState {
                issues,
                ..Default::default()
            },
            root,
        )
        .unwrap();
    }

    #[test]
    fn link_is_symmetric() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1", "test-2"]);

        link_issues(root, "test-1", "test-2").unwrap();

        let state = config::load_state(root);
        assert!(state.issues[0].is_linked_to("test-2"));
        assert!(state.issues[1].is_linked_to("test-1"));
    }

    #[test]
    fn link_is_idempotent_and_case_insensitive() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1", "test-2"]);

        link_issues(root, "test-1", "test-2").unwrap();
        link_issues(root, "TEST-1", "TEST-2").unwrap();

        let state = config::load_state(root);
        assert_eq!(state.issues[0].linked_issues.len(), 1);
        assert_eq!(state.issues[1].linked_issues.len(), 1);
    }

    #[test]
    fn link_rejects_self() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        assert!(link_issues(root, "test-1", "test-1").is_err());
    }

    #[test]
    fn link_rejects_missing_issue() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        assert!(link_issues(root, "test-1", "test-99").is_err());
    }

    #[test]
    fn unlink_removes_both_sides() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1", "test-2"]);
        link_issues(root, "test-1", "test-2").unwrap();

        unlink_issues(root, "test-1", "test-2").unwrap();

        let state = config::load_state(root);
        assert!(state.issues[0].linked_issues.is_empty());
        assert!(state.issues[1].linked_issues.is_empty());
    }

    #[test]
    fn delete_strips_link_references() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1", "test-2", "test-3"]);
        link_issues(root, "test-1", "test-2").unwrap();
        link_issues(root, "test-2", "test-3").unwrap();

        delete_issue(root, "test-2").unwrap();

        let state = config::load_state(root);
        assert!(state.issues.iter().all(|i| !i.is_linked_to("test-2")));
    }

    #[test]
    fn a_report_is_saved_on_the_card_and_shown() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        report_issue(root, "TEST-1", ReportOutcome::Done, "First").unwrap();
        report_issue(root, "test-1", ReportOutcome::Blocked, "Need\nthe key").unwrap();

        let shown = show_issue(root, "test-1", false).unwrap();
        assert!(shown.contains("Report:   blocked "), "{shown}");
        assert!(shown.contains(" ago: Need the key"), "{shown}");
        assert!(!shown.contains("First"), "{shown}");
    }

    #[test]
    fn an_empty_or_endless_report_is_refused() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        for text in [" \n", &"x".repeat(MAX_REPORT_CHARS + 1)] {
            assert!(report_issue(root, "test-1", ReportOutcome::Done, text).is_err());
        }
        assert_eq!(config::load_state(root).issues[0].report, None);
    }

    #[test]
    fn linked_component_spans_chain() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1", "test-2", "test-3", "test-4"]);
        link_issues(root, "test-1", "test-2").unwrap();
        link_issues(root, "test-2", "test-3").unwrap();

        let state = config::load_state(root);
        let component = linked_component(&state.issues, "test-1");

        assert!(component.contains("test-1"));
        assert!(component.contains("test-2"));
        assert!(component.contains("test-3"));
        assert!(!component.contains("test-4"));
    }

    #[test]
    fn detach_linear_removes_matching_link() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);
        attach_linear(root, "test-1", LinkedLinear::bare("VIL-1")).unwrap();
        attach_linear(root, "test-1", LinkedLinear::bare("VIL-2")).unwrap();

        let updated = detach_linear(root, "test-1", "vil-1").unwrap();

        assert_eq!(updated.linear_identifiers(), vec!["VIL-2"]);
    }

    #[test]
    fn detach_linear_errors_when_not_linked() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        assert!(detach_linear(root, "test-1", "VIL-1").is_err());
    }

    #[test]
    fn detach_pr_removes_matching_link() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);
        attach_pr(root, "test-1", 41).unwrap();
        attach_pr(root, "test-1", 42).unwrap();

        let updated = detach_pr(root, "test-1", 41).unwrap();

        assert_eq!(updated.pr_numbers(), vec![42]);
    }

    #[test]
    fn detach_pr_errors_when_not_linked() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);

        assert!(detach_pr(root, "test-1", 42).is_err());
    }

    #[test]
    fn clear_linear_and_pr_remove_all_links() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1"]);
        attach_linear(root, "test-1", LinkedLinear::bare("VIL-1")).unwrap();
        attach_linear(root, "test-1", LinkedLinear::bare("VIL-2")).unwrap();
        attach_pr(root, "test-1", 42).unwrap();

        let updated = clear_linear(root, "test-1").unwrap();
        assert!(updated.linear_links.is_empty());

        let updated = clear_pr(root, "test-1").unwrap();
        assert!(updated.github_pr_links.is_empty());
    }

    #[test]
    fn list_linked_filters_to_component() {
        let dir = setup_project();
        let root = dir.path();
        seed_issues(root, &["test-1", "test-2", "test-3"]);
        link_issues(root, "test-1", "test-2").unwrap();

        let output = list_issues(
            root,
            &ListOptions {
                column: None,
                json: false,
                linked: Some("test-1".into()),
            },
        )
        .unwrap();

        assert!(output.contains("test-1"));
        assert!(output.contains("test-2"));
        assert!(!output.contains("test-3"));
    }
}
