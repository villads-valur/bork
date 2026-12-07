//! What the board keeps in step with the Rex app when agent sessions run in
//! Rex: the sidebar order, each agent tab's name, and the needs-you records
//! on the board's own tab. The board only builds one when it runs in Rex.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::app::{App, Project};
use crate::attention::Attention;
use crate::config;
use crate::external::{agent, rex};
use crate::types::{Column, Issue};

/// How often the board is compared with what Rex was last told.
const SYNC_INTERVAL: Duration = Duration::from_secs(1);

/// How long after a failed sidebar or tab change the sync redoes them.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// Longest Rex tab name, in characters, before the title is cut.
const MAX_TAB_NAME_CHARS: usize = 48;

#[derive(Default)]
pub struct RexSync {
    last_sync: Option<Instant>,
    /// The sidebar layout last applied.
    sidebar: Vec<rex::SidebarEntry>,
    /// Set while a thread applies a sidebar layout.
    arranging: Arc<AtomicBool>,
    /// Set when a sidebar or tab change failed, so they are redone after
    /// `RETRY_AFTER` (at `retry_at`).
    failed: Arc<AtomicBool>,
    retry_at: Option<Instant>,
    /// The last failure logged, so a lasting one (Remote Control off) is
    /// logged once.
    last_error: Arc<Mutex<String>>,
    /// Tab names last set, by session.
    tab_names: HashMap<String, String>,
    /// Needs-you records reported, by record id: (title, message).
    reported: HashMap<String, (String, String)>,
}

impl RexSync {
    /// Push what changed on the board to Rex, at most once per
    /// `SYNC_INTERVAL`. `out` is the board's terminal, where needs-you
    /// records are written.
    pub fn tick(&mut self, app: &App, out: &mut impl Write) {
        if self
            .last_sync
            .is_some_and(|at| at.elapsed() < SYNC_INTERVAL)
        {
            return;
        }
        let now = Instant::now();
        self.last_sync = Some(now);
        if self.failed.swap(false, Ordering::AcqRel) {
            self.retry_at = Some(now + RETRY_AFTER);
        }
        if self.retry_at.is_some_and(|at| now >= at) {
            self.retry_at = None;
            self.sidebar.clear();
            self.tab_names.clear();
        }
        self.arrange_sidebar(app);
        self.name_tabs(app);
        self.report_needs_you(app, out);
    }

    /// Mirror the board in Rex's sidebar: each project's agent sessions in
    /// column order, with Done collapsed. Applied on a background thread,
    /// and only when the layout changes, so a user's own sidebar tweaks
    /// stick until the board moves.
    fn arrange_sidebar(&mut self, app: &App) {
        let wanted = sidebar_entries(app);
        if wanted == self.sidebar || self.arranging.swap(true, Ordering::AcqRel) {
            return;
        }
        self.sidebar = wanted.clone();
        let arranging = Arc::clone(&self.arranging);
        let report = self.failure_report(app);
        thread::spawn(move || {
            if let Err(e) = rex::arrange_sidebar(&wanted) {
                report(format!("Rex sidebar not arranged: {e}"));
            }
            arranging.store(false, Ordering::Release);
        });
    }

    /// Keep each live agent session's first tab named after its card, so a
    /// new session or a retitle shows in Rex. Renames run on a background
    /// thread.
    fn name_tabs(&mut self, app: &App) {
        let mut changes = Vec::new();
        let mut live = HashMap::new();
        for project in &app.projects {
            for (issue, session) in live_agent_sessions(project) {
                let name = tab_name(issue);
                if self.tab_names.get(&session) != Some(&name) {
                    changes.push((session.clone(), name.clone()));
                }
                live.insert(session, name);
            }
        }
        self.tab_names = live;
        if changes.is_empty() {
            return;
        }
        let report = self.failure_report(app);
        thread::spawn(move || {
            for (session, name) in changes {
                if let Err(e) = rex::rename_window(&session, &name) {
                    report(format!("Rex tab not renamed: {e}"));
                }
            }
        });
    }

    /// A callback for a background thread's failure: it marks the sync for
    /// a retry and logs the error to the focused project's `errors.log`,
    /// unless it was the last one logged.
    fn failure_report(&self, app: &App) -> impl Fn(String) + Send + 'static {
        let failed = Arc::clone(&self.failed);
        let last_error = Arc::clone(&self.last_error);
        let project_root = app.project().config.project_root.clone();
        move |error: String| {
            failed.store(true, Ordering::Release);
            let mut last = last_error.lock().unwrap_or_else(|e| e.into_inner());
            if *last != error {
                config::append_error_log(&project_root, std::slice::from_ref(&error));
                *last = error;
            }
        }
    }

    /// Report every card that needs you to Rex as a blocked `OSC 7501`
    /// record on the board's terminal, so Rex marks the board's tab and
    /// session and can notify. Writes only what changed since the last
    /// report.
    fn report_needs_you(&mut self, app: &App, out: &mut impl Write) {
        let wanted = needs_you_records(app);
        if wanted == self.reported {
            return;
        }
        let sequences = status_changes(&self.reported, &wanted);
        // Best effort: a failed write is retried on the next tick.
        if out
            .write_all(sequences.as_bytes())
            .and_then(|()| out.flush())
            .is_ok()
        {
            self.reported = wanted;
        }
    }
}

/// The project's agentic cards that have a live session, with the session.
fn live_agent_sessions(project: &Project) -> impl Iterator<Item = (&Issue, String)> {
    project.issues.iter().filter_map(|issue| {
        let session = issue.session_name(&project.config.project_name);
        (issue.kind.is_agentic() && project.is_session_alive(&session)).then_some((issue, session))
    })
}

/// Each project's agent sessions in column order, Done collapsed.
fn sidebar_entries(app: &App) -> Vec<rex::SidebarEntry> {
    let mut entries = Vec::new();
    for project in &app.projects {
        let mut cards: Vec<(&Issue, String)> = live_agent_sessions(project).collect();
        // Stable, so cards keep the board's order within a column.
        cards.sort_by_key(|(issue, _)| Column::ALL.iter().position(|c| *c == issue.column));
        entries.extend(cards.into_iter().map(|(issue, session)| rex::SidebarEntry {
            session,
            collapsed: issue.column == Column::Done,
        }));
    }
    entries
}

/// The card's id and title, as tab names and needs-you records show it.
fn card_label(issue: &Issue) -> String {
    format!("{} {}", issue.id, issue.title.trim())
}

/// The agent's Rex tab name: its card's id and title, cut to
/// `MAX_TAB_NAME_CHARS`. The agent's name when the card has no title.
fn tab_name(issue: &Issue) -> String {
    if issue.title.trim().is_empty() {
        return agent::display_name(issue.agent_kind).to_string();
    }
    let name = card_label(issue);
    if name.chars().count() <= MAX_TAB_NAME_CHARS {
        return name;
    }
    let cut: String = name.chars().take(MAX_TAB_NAME_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// `<project>/<issue id>` -> (card label, why it needs you).
fn needs_you_records(app: &App) -> HashMap<String, (String, String)> {
    let mut records = HashMap::new();
    for project in &app.projects {
        for issue in &project.issues {
            let Some(message) = needs_you_message(project, issue) else {
                continue;
            };
            let id = format!("{}/{}", project.config.project_name, issue.id);
            records.insert(id, (card_label(issue), message.to_string()));
        }
    }
    records
}

fn needs_you_message(project: &Project, issue: &Issue) -> Option<&'static str> {
    if !project.needs_you(issue) {
        return None;
    }
    let attention = project
        .attention_for(issue)
        .filter(|attention| attention.needs_you());
    Some(match attention {
        None => "Comments are waiting for you",
        Some(Attention::ReadyToMerge) => "PR is ready to merge",
        Some(Attention::ChecksFailing) => "PR checks are failing",
        Some(Attention::ChangesRequested) => "Changes requested on the PR",
        Some(Attention::ChecksAndChanges) => "Changes requested and PR checks failing",
        Some(Attention::NeedsRebase) => "PR needs a rebase",
        Some(Attention::NeedsUpdate) => "PR is behind its base",
        Some(Attention::Blocked) => "PR merge is blocked",
        Some(Attention::Queue(_)) => "PR left the merge queue",
        Some(Attention::AgentBlocked) => "Agent is waiting for you",
        Some(Attention::AgentError) => "Agent reported an error",
    })
}

/// The `OSC 7501` reports that turn `reported` into `wanted`: clears for
/// records that went away, reports for new or changed ones.
fn status_changes(
    reported: &HashMap<String, (String, String)>,
    wanted: &HashMap<String, (String, String)>,
) -> String {
    let mut sequences = String::new();
    for id in reported.keys().filter(|id| !wanted.contains_key(*id)) {
        sequences.push_str(&rex::clear_status(id));
    }
    for (id, record) in wanted {
        if reported.get(id) != Some(record) {
            sequences.push_str(&rex::blocked_status(id, &record.0, &record.1));
        }
    }
    sequences
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AgentKind;

    #[test]
    fn status_reports_only_what_changed() {
        let record = |title: &str, message: &str| (title.to_string(), message.to_string());
        let reported = HashMap::from([
            ("p/gone".to_string(), record("A", "x")),
            ("p/same".to_string(), record("B", "y")),
            ("p/changed".to_string(), record("C", "old")),
        ]);
        let wanted = HashMap::from([
            ("p/same".to_string(), record("B", "y")),
            ("p/changed".to_string(), record("C", "new")),
            ("p/new".to_string(), record("D", "z")),
        ]);
        let sequences = status_changes(&reported, &wanted);
        assert!(sequences.contains(&rex::clear_status("p/gone")));
        assert!(sequences.contains(&rex::blocked_status("p/changed", "C", "new")));
        assert!(sequences.contains(&rex::blocked_status("p/new", "D", "z")));
        assert!(!sequences.contains("id=p/same"));
        assert!(status_changes(&wanted, &wanted).is_empty());
    }

    #[test]
    fn tabs_are_named_after_the_card() {
        let mut issue = Issue::new("bork-1", "Fix bug", Column::Todo, AgentKind::Claude);
        assert_eq!(tab_name(&issue), "bork-1 Fix bug");

        issue.title = "  ".into();
        assert_eq!(tab_name(&issue), "claude");

        issue.title = "Remove the old Agent PDF OCR chain and its feature flag everywhere".into();
        let name = tab_name(&issue);
        assert_eq!(name.chars().count(), MAX_TAB_NAME_CHARS);
        assert!(name.starts_with("bork-1 Remove the old"));
        assert!(name.ends_with('…'));
    }
}
