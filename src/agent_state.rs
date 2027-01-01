//! What each issue's agent is doing. The board and the CLI
//! (`bork issue list`, `show`, `wait`, `tell`) resolve it with the same rules
//! here. Under Rex the board also knows the statuses agents report to their
//! terminal. Those build up in its own process, so the CLI has only the hooks'.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::{self, AppConfig};
use crate::external::agent;
use crate::external::mux::{self, SessionPoll};
use crate::types::{AgentKind, AgentStatus, AgentStatusInfo, Issue, IssueKind, IssueReport};

/// How long a Busy agent may go without a hook before its card says the
/// status is unknown. Tool calls report as they start and end, so only a
/// single very long run, or a turn that ended without a stop event, gets
/// here.
pub const BUSY_UNKNOWN_AFTER_SECS: u64 = 30 * 60;

/// A cached agent status file: its last-seen (mtime, size) and parsed contents.
/// Directory mtime is deliberately not used as a key because rewriting an
/// existing status file in place leaves the directory mtime unchanged.
#[derive(Clone)]
struct CachedStatus {
    mtime: Option<SystemTime>,
    size: u64,
    info: AgentStatusInfo,
}

/// Per-file cache of the agent status files. Each poller thread owns one so the
/// unchanged JSON files it sees every tick are not reread or reparsed. Keyed on
/// the full file path, so a single cache can serve many project directories.
#[derive(Default)]
pub struct AgentStatusCache {
    files: HashMap<PathBuf, CachedStatus>,
}

impl AgentStatusCache {
    pub fn read(&mut self, status_dir: &Path) -> HashMap<String, AgentStatusInfo> {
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

/// One poll of the sessions and the status files, as the rules read it.
pub struct SessionFacts<'a> {
    pub active: &'a HashSet<String>,
    pub exited: &'a HashSet<String>,
    /// Empty under Rex.
    pub created: &'a HashMap<String, u64>,
    pub statuses: &'a HashMap<String, AgentStatusInfo>,
    /// When the sessions were polled, in seconds since the epoch.
    pub polled_at: u64,
}

impl<'a> SessionFacts<'a> {
    pub fn resolve(&self, session: &str, kind: AgentKind) -> AgentStatus {
        if !self.active.contains(session) {
            return AgentStatus::Stopped;
        }
        // The pane is back at its shell, so whatever the agent last
        // reported is over.
        if self.exited.contains(session) {
            return AgentStatus::Exited;
        }

        if let Some(info) = self.reported(session) {
            // Claude hooks older than bork 0ad6424 wrote these after you'd
            // already answered (and on every idle reminder), without an
            // activity. Agents keep the hooks they started with, so such
            // files linger; only the current hooks name the open prompt.
            let legacy_waiting = matches!(
                info.status,
                AgentStatus::WaitingInput | AgentStatus::WaitingApproval
            ) && info.activity.as_deref().is_none_or(str::is_empty);
            if legacy_waiting {
                return AgentStatus::Idle;
            }
            if self.quiet_busy_secs(session, info).is_some() {
                return AgentStatus::Unknown;
            }
            return info.status;
        }

        // A live session that hasn't reported. Where the session's age is
        // known and the agent has status hooks, that is unknown, not idle.
        let reports = agent::provider(kind).reports_status();
        if self.created.contains_key(session) && reports {
            return AgentStatus::Unknown;
        }
        AgentStatus::Idle
    }

    /// What a waiting agent asks: its question, or the tool call it wants
    /// approved.
    pub fn prompt(&self, session: &str, kind: AgentKind) -> Option<&'a str> {
        match self.resolve(session, kind) {
            AgentStatus::WaitingInput
            | AgentStatus::WaitingPermission
            | AgentStatus::WaitingApproval => self.reported(session)?.prompt.as_deref(),
            _ => None,
        }
    }

    /// What the session's agent last reported. A status written before the
    /// session existed was left by an earlier session with the same name.
    pub fn reported(&self, session: &str) -> Option<&'a AgentStatusInfo> {
        let created = self.created.get(session).copied();
        self.statuses
            .get(session)
            .filter(|info| created.is_none_or(|created| info.updated_at / 1000 >= created))
    }

    /// The issue's report, unless the agent got a prompt after it.
    pub fn report<'b>(&self, session: &str, issue: &'b Issue) -> Option<&'b IssueReport> {
        // Also from an earlier session: what it was told last still holds.
        let prompted_at = self.statuses.get(session).and_then(|info| info.prompted_at);
        issue
            .report
            .as_ref()
            .filter(|report| prompted_at.is_none_or(|prompted_at| report.at >= prompted_at))
    }

    /// How long a Busy agent has gone without a hook, once that is too long
    /// to take its word for it: it may be on a long run, or its turn ended
    /// without a stop event. Only where the session poll gives session
    /// facts: Rex reports a status once, when it changes, so a long turn is
    /// silent there.
    pub fn quiet_busy_secs(&self, session: &str, info: &AgentStatusInfo) -> Option<u64> {
        if info.status != AgentStatus::Busy || !self.created.contains_key(session) {
            return None;
        }
        let quiet = self.polled_at.saturating_sub(info.updated_at / 1000);
        (quiet >= BUSY_UNKNOWN_AFTER_SECS).then_some(quiet)
    }
}

/// One issue's agent, as the CLI reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentState {
    pub session: String,
    pub status: AgentStatus,
    /// What the agent asks: its open question, the tool call it wants
    /// approved, or the question its last turn ended on.
    pub asks: Option<String>,
    /// What the agent said about its work, if nobody prompted it since.
    pub report: Option<IssueReport>,
    /// When the agent's status last changed, in milliseconds since the epoch.
    /// `None` when this session never reported one. An agent without status
    /// hooks has only its `report` to go by.
    pub reported_at: Option<u64>,
    /// The agent finished a turn with a reply, rather than sitting at a
    /// prompt it was just started on.
    pub replied: bool,
    /// How old the session is. `None` when stopped, and under Rex.
    pub session_age_secs: Option<u64>,
}

/// The agents of one project at one moment, read from scratch. The board
/// keeps its own from background polls.
pub struct AgentSnapshot {
    project_name: String,
    poll: SessionPoll,
    statuses: HashMap<String, AgentStatusInfo>,
}

impl AgentSnapshot {
    pub fn take(config: &AppConfig) -> Self {
        // Sessions first: a status written in between is newer than the
        // session it belongs to, never older.
        let poll = mux::poll_sessions();
        let status_dir = config::agent_status_dir(&config.project_root);
        let statuses = AgentStatusCache::default().read(&status_dir);
        Self {
            project_name: config.project_name.clone(),
            poll,
            statuses,
        }
    }

    /// `None` for a todo card, which has no agent.
    pub fn agent(&self, issue: &Issue) -> Option<AgentState> {
        if issue.kind == IssueKind::NonAgentic {
            return None;
        }
        let session = issue.session_name(&self.project_name);
        let facts = SessionFacts {
            active: &self.poll.names,
            exited: &self.poll.exited,
            created: &self.poll.created,
            statuses: &self.statuses,
            polled_at: self.poll.at,
        };
        let status = facts.resolve(&session, issue.agent_kind);
        let info = facts
            .reported(&session)
            .filter(|_| status != AgentStatus::Stopped);
        let asks = match status {
            AgentStatus::Idle => info.and_then(|info| info.reply.clone()),
            // OpenCode puts what it wants approved in `activity`.
            AgentStatus::WaitingPermission => {
                info.and_then(|info| info.prompt.clone().or_else(|| info.activity.clone()))
            }
            _ => facts.prompt(&session, issue.agent_kind).map(str::to_string),
        };
        let report = facts.report(&session, issue).cloned();
        let silent = !agent::provider(issue.agent_kind).reports_status();
        let only_report = report.as_ref().filter(|_| silent);
        Some(AgentState {
            status,
            asks,
            reported_at: info
                .map(|info| info.updated_at)
                .or(only_report.map(|report| report.at)),
            replied: only_report.is_some() || info.is_some_and(|info| info.replied_at.is_some()),
            report,
            session_age_secs: self
                .poll
                .created
                .get(&session)
                .map(|created| self.poll.at.saturating_sub(*created)),
            session,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_issue;
    use crate::types::{Column, ReportOutcome};

    fn snapshot(info: Option<AgentStatusInfo>) -> AgentSnapshot {
        let session = "bork-bork-1".to_string();
        AgentSnapshot {
            project_name: "bork".into(),
            poll: SessionPoll {
                names: HashSet::from([session.clone()]),
                created: HashMap::from([(session.clone(), 100)]),
                at: 160,
                ..Default::default()
            },
            statuses: info.map(|info| (session, info)).into_iter().collect(),
        }
    }

    fn info(status: AgentStatus, secs: u64) -> AgentStatusInfo {
        AgentStatusInfo {
            status,
            updated_at: secs * 1000,
            ..Default::default()
        }
    }

    #[test]
    fn a_waiting_agent_says_what_it_asks() {
        let state = snapshot(Some(AgentStatusInfo {
            activity: Some("AskUserQuestion".into()),
            prompt: Some("Red or blue?".into()),
            ..info(AgentStatus::WaitingInput, 150)
        }))
        .agent(&test_issue("bork-1", Column::InProgress))
        .unwrap();
        assert_eq!(state.status, AgentStatus::WaitingInput);
        assert_eq!(state.asks.as_deref(), Some("Red or blue?"));
        assert_eq!(state.session_age_secs, Some(60));
    }

    #[test]
    fn a_permission_without_a_prompt_asks_for_its_activity() {
        let state = snapshot(Some(AgentStatusInfo {
            activity: Some("Run git push".into()),
            ..info(AgentStatus::WaitingPermission, 150)
        }))
        .agent(&test_issue("bork-1", Column::InProgress))
        .unwrap();
        assert_eq!(state.asks.as_deref(), Some("Run git push"));
    }

    #[test]
    fn a_status_from_an_earlier_session_is_not_reported() {
        let state = snapshot(Some(AgentStatusInfo {
            reply: Some("Shall I push?".into()),
            ..info(AgentStatus::Idle, 50)
        }))
        .agent(&test_issue("bork-1", Column::InProgress))
        .unwrap();
        assert_eq!(state.status, AgentStatus::Unknown);
        assert_eq!((state.asks, state.reported_at), (None, None));
    }

    #[test]
    fn a_stopped_agent_asks_nothing() {
        let mut snapshot = snapshot(Some(AgentStatusInfo {
            reply: Some("Shall I push?".into()),
            ..info(AgentStatus::Idle, 150)
        }));
        snapshot.poll = SessionPoll::default();
        let state = snapshot
            .agent(&test_issue("bork-1", Column::InProgress))
            .unwrap();
        assert_eq!(state.status, AgentStatus::Stopped);
        assert_eq!(state.asks, None);
    }

    fn reported(at: u64) -> Issue {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.report = Some(IssueReport {
            outcome: ReportOutcome::Done,
            text: "PR is open".into(),
            at,
        });
        issue
    }

    #[test]
    fn a_report_counts_until_the_agent_gets_another_prompt() {
        let snapshot = snapshot(Some(AgentStatusInfo {
            prompted_at: Some(140_000),
            ..info(AgentStatus::Idle, 150)
        }));
        let report = |at| snapshot.agent(&reported(at)).unwrap().report;
        assert_eq!(report(145_000).unwrap().text, "PR is open");
        assert_eq!(report(130_000), None);
    }

    #[test]
    fn a_report_is_the_only_sign_of_life_from_an_agent_without_hooks() {
        let mut issue = reported(145_000);
        issue.agent_kind = AgentKind::Cursor;
        let state = snapshot(None).agent(&issue).unwrap();
        assert_eq!(state.status, AgentStatus::Idle);
        assert_eq!((state.reported_at, state.replied), (Some(145_000), true));
    }

    #[test]
    fn a_todo_card_has_no_agent() {
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.kind = IssueKind::NonAgentic;
        assert_eq!(snapshot(None).agent(&issue), None);
    }
}
