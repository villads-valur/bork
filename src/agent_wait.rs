//! `bork issue wait`: block until an agent stops working.
//!
//! A wait usually runs in a loop, and an agent that stopped stays stopped
//! until someone acts on it. So each wait returns a cursor naming the stops
//! it has already reported, and the next one skips those. A stop that
//! happens between two waits isn't in the cursor, so it is never missed.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::agent_state::{AgentSnapshot, AgentState};
use crate::config;
use crate::ops;
use crate::types::{AgentStatus, Column, IssueKind};

const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How long an agent may sit at its prompt, or not report at all, after it
/// starts: it is loading, and its first prompt is on the way.
const START_GRACE_SECS: u64 = 30;

pub struct WaitOptions {
    pub ids: Vec<String>,
    /// Also wait on the cards linked to this one that are in progress or in
    /// review.
    pub linked: Option<String>,
    pub after: Option<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watched {
    pub id: String,
    pub agent: AgentState,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WaitReport {
    /// The agents that stopped. Empty when the wait timed out.
    pub stopped: Vec<Watched>,
    /// The other agents it waited on.
    pub others: Vec<Watched>,
    pub cursor: Cursor,
}

/// Which stop of each agent has been reported, as `<id>=<status>@<time>`
/// joined by commas.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cursor(BTreeMap<String, String>);

impl Cursor {
    fn parse(text: &str) -> anyhow::Result<Self> {
        text.split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| match part.split_once('=') {
                Some((id, stop)) if stop.contains('@') => {
                    Ok((ops::issue_id_key(id), stop.to_string()))
                }
                _ => anyhow::bail!(
                    "'{part}' isn't a cursor; pass --after what the last wait printed"
                ),
            })
            .collect::<anyhow::Result<_>>()
            .map(Self)
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, (id, stop)) in self.0.iter().enumerate() {
            let separator = if index > 0 { "," } else { "" };
            write!(f, "{separator}{id}={stop}")?;
        }
        Ok(())
    }
}

/// Names this stop of the agent, or `None` while it works or starts up.
fn stop_of(agent: &AgentState, now_ms: u64) -> Option<String> {
    let starting = match agent.status {
        AgentStatus::Busy => return None,
        // It may have been started a moment ago, before its first prompt.
        AgentStatus::Idle if !agent.replied => agent
            .reported_at
            .is_some_and(|at| now_ms.saturating_sub(at) < START_GRACE_SECS * 1000),
        AgentStatus::Unknown if agent.reported_at.is_none() => agent
            .session_age_secs
            .is_some_and(|age| age < START_GRACE_SECS),
        _ => false,
    };
    (!starting).then(|| format!("{:?}@{}", agent.status, agent.reported_at.unwrap_or(0)))
}

pub fn wait(project_root: &Path, opts: &WaitOptions) -> anyhow::Result<WaitReport> {
    let config = config::load_config_from(project_root);
    let cursor = Cursor::parse(opts.after.as_deref().unwrap_or_default())?;

    // A typo should fail now, not be waited on. Later, a deleted card only
    // drops out.
    let issues = config::load_state(project_root).issues;
    for id in &opts.ids {
        let issue = ops::find_issue(&issues, id)?;
        if issue.kind == IssueKind::NonAgentic {
            anyhow::bail!("{} is a todo card, which has no agent", issue.id);
        }
    }
    if let Some(anchor) = &opts.linked {
        ops::find_issue(&issues, anchor)?;
    }

    // Reread every time, so cards spawned during the wait join a --linked one.
    let observe = || {
        let issues = config::load_state(project_root).issues;
        let snapshot = AgentSnapshot::take(&config);
        let linked = opts
            .linked
            .as_deref()
            .map(|anchor| (anchor, ops::linked_component(&issues, anchor)));
        issues
            .iter()
            .filter(|issue| {
                let named = opts.ids.iter().any(|id| ops::same_issue_id(id, &issue.id));
                let in_group = linked.as_ref().is_some_and(|(anchor, group)| {
                    matches!(issue.column, Column::InProgress | Column::CodeReview)
                        && !ops::same_issue_id(anchor, &issue.id)
                        && group.contains(&ops::issue_id_key(&issue.id))
                });
                named || in_group
            })
            .filter_map(|issue| {
                Some(Watched {
                    id: issue.id.clone(),
                    agent: snapshot.agent(issue)?,
                })
            })
            .collect()
    };
    wait_until_stopped(observe, cursor, opts.timeout, POLL_INTERVAL)
}

fn wait_until_stopped(
    mut observe: impl FnMut() -> Vec<Watched>,
    mut cursor: Cursor,
    timeout: Duration,
    interval: Duration,
) -> anyhow::Result<WaitReport> {
    let deadline = Instant::now() + timeout;
    let mut previous: HashMap<String, String> = HashMap::new();
    loop {
        let agents = observe();
        if agents.is_empty() {
            anyhow::bail!("no agents to wait for");
        }

        let now_ms = crate::clock::unix_now_millis();
        let mut stops = HashMap::new();
        let mut reported = cursor.clone();
        let mut stopped = Vec::new();
        let mut others = Vec::new();
        for watched in agents {
            let key = ops::issue_id_key(&watched.id);
            let Some(stop) = stop_of(&watched.agent, now_ms) else {
                // Working again, so its next stop is news whatever it is.
                cursor.0.remove(&key);
                reported.0.remove(&key);
                others.push(watched);
                continue;
            };
            // Only a stop that two polls agree on: a question is reported by
            // two hooks in a row, and an agent can be idle for a moment
            // between turns.
            let settled = previous.get(&key) == Some(&stop);
            if settled && cursor.0.get(&key) != Some(&stop) {
                reported.0.insert(key.clone(), stop.clone());
                stopped.push(watched);
            } else {
                others.push(watched);
            }
            stops.insert(key, stop);
        }

        if !stopped.is_empty() || Instant::now() >= deadline {
            return Ok(WaitReport {
                stopped,
                others,
                cursor: reported,
            });
        }
        previous = stops;
        thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// How an agent stopped: what it reported, if it did, and what it asks.
fn describe(agent: &AgentState) -> String {
    let mut text = match (&agent.report, agent.status) {
        (Some(report), AgentStatus::Idle) => format!("{} ({})", report.outcome, report.text),
        (Some(report), status) => {
            format!("{status}, reported {} ({})", report.outcome, report.text)
        }
        (None, AgentStatus::Idle) => "idle, no report".to_string(),
        (None, status) => status.to_string(),
    };
    if let Some(asks) = &agent.asks {
        text.push_str(&format!(", asks: {asks}"));
    }
    text
}

pub fn format_report(
    report: &WaitReport,
    opts: &WaitOptions,
    json: bool,
) -> anyhow::Result<String> {
    if json {
        let rows = |watched: &[Watched]| -> Vec<serde_json::Value> {
            watched
                .iter()
                .map(|w| {
                    serde_json::json!({
                        "id": w.id,
                        "agent_status": w.agent.status,
                        "agent_asks": w.agent.asks,
                        "report": w.agent.report,
                    })
                })
                .collect()
        };
        return Ok(serde_json::to_string_pretty(&serde_json::json!({
            "stopped": rows(&report.stopped),
            "others": rows(&report.others),
            "after": report.cursor.to_string(),
        }))?);
    }

    let mut lines: Vec<String> = report
        .stopped
        .iter()
        .map(|watched| format!("{}: {}", watched.id, describe(&watched.agent)))
        .collect();
    if lines.is_empty() {
        lines.push("No agent stopped before the timeout".to_string());
    }
    if !report.others.is_empty() {
        let others: Vec<String> = report
            .others
            .iter()
            .map(|watched| format!("{} ({})", watched.id, watched.agent.status))
            .collect();
        lines.push(format!("Nothing new from: {}", others.join(", ")));
    }

    let mut next = "bork issue wait".to_string();
    for id in &opts.ids {
        next.push_str(&format!(" {id}"));
    }
    if let Some(linked) = &opts.linked {
        next.push_str(&format!(" --linked {linked}"));
    }
    let cursor = report.cursor.to_string();
    if !cursor.is_empty() {
        next.push_str(&format!(" --after '{cursor}'"));
    }
    lines.push(format!("Wait for the next: {next}"));
    Ok(lines.join("\n"))
}

/// `90s`, `15m` or `2h`.
pub fn parse_timeout(text: &str) -> Result<Duration, String> {
    let invalid = || format!("'{text}' isn't a duration like 90s, 15m or 2h");
    let unit = text.chars().last().ok_or_else(invalid)?;
    let secs_per_unit = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        _ => return Err(invalid()),
    };
    let count: u32 = text[..text.len() - 1].parse().map_err(|_| invalid())?;
    Ok(Duration::from_secs(u64::from(count) * secs_per_unit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{IssueReport, ReportOutcome};

    fn agent(id: &str, status: AgentStatus, reported_at: u64) -> Watched {
        Watched {
            id: id.into(),
            agent: AgentState {
                session: format!("bork-{id}"),
                status,
                asks: None,
                report: None,
                reported_at: Some(reported_at),
                replied: true,
                session_age_secs: Some(600),
            },
        }
    }

    /// Runs a wait over scripted polls. The last one repeats.
    fn run(polls: Vec<Vec<Watched>>, after: &str) -> WaitReport {
        let mut polls = polls.into_iter().peekable();
        let observe = move || {
            let poll = polls.next().unwrap();
            if polls.peek().is_none() {
                polls = vec![poll.clone()].into_iter().peekable();
            }
            poll
        };
        wait_until_stopped(
            observe,
            Cursor::parse(after).unwrap(),
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .unwrap()
    }

    fn ids(watched: &[Watched]) -> Vec<&str> {
        watched.iter().map(|w| w.id.as_str()).collect()
    }

    #[test]
    fn returns_the_agent_that_stopped_and_names_the_ones_still_working() {
        let report = run(
            vec![
                vec![
                    agent("bork-1", AgentStatus::Busy, 10),
                    agent("bork-2", AgentStatus::Busy, 10),
                ],
                vec![
                    agent("bork-1", AgentStatus::WaitingInput, 20),
                    agent("bork-2", AgentStatus::Busy, 20),
                ],
            ],
            "",
        );
        assert_eq!(ids(&report.stopped), ["bork-1"]);
        assert_eq!(ids(&report.others), ["bork-2"]);
        assert_eq!(report.cursor.to_string(), "bork-1=WaitingInput@20");
    }

    #[test]
    fn a_stop_in_the_cursor_is_not_reported_again() {
        let report = run(
            vec![vec![agent("bork-1", AgentStatus::Idle, 20)]],
            "bork-1=Idle@20",
        );
        assert!(report.stopped.is_empty());
        assert_eq!(report.cursor.to_string(), "bork-1=Idle@20");
    }

    #[test]
    fn a_stop_between_two_waits_is_reported() {
        let report = run(
            vec![vec![agent("bork-1", AgentStatus::Idle, 30)]],
            "bork-1=Idle@20",
        );
        assert_eq!(ids(&report.stopped), ["bork-1"]);
    }

    #[test]
    fn stopping_the_same_way_after_working_again_is_reported() {
        let gone = || {
            let mut gone = agent("bork-1", AgentStatus::Stopped, 0);
            gone.agent.reported_at = None;
            gone
        };
        let report = run(
            vec![
                vec![gone()],
                vec![agent("bork-1", AgentStatus::Busy, 30)],
                vec![gone()],
            ],
            "bork-1=Stopped@0",
        );
        assert_eq!(ids(&report.stopped), ["bork-1"]);
    }

    #[test]
    fn a_question_reported_by_two_hooks_is_one_stop() {
        let report = run(
            vec![
                vec![agent("bork-1", AgentStatus::WaitingInput, 20)],
                vec![agent("bork-1", AgentStatus::WaitingInput, 21)],
            ],
            "",
        );
        assert_eq!(report.cursor.to_string(), "bork-1=WaitingInput@21");
    }

    #[test]
    fn an_agent_that_is_still_starting_has_not_stopped() {
        let now = 1_000_000;
        let mut at_prompt = agent("bork-1", AgentStatus::Idle, now - 2_000).agent;
        at_prompt.replied = false;
        assert_eq!(stop_of(&at_prompt, now), None);
        assert!(stop_of(&at_prompt, now + 60_000).is_some());

        let mut silent = agent("bork-1", AgentStatus::Unknown, 0).agent;
        silent.reported_at = None;
        silent.session_age_secs = Some(5);
        assert_eq!(stop_of(&silent, now), None);
        silent.session_age_secs = Some(60);
        assert!(stop_of(&silent, now).is_some());
    }

    #[test]
    fn the_report_says_what_is_asked_and_how_to_wait_on() {
        let mut asking = agent("bork-1", AgentStatus::WaitingInput, 20);
        asking.agent.asks = Some("Red or blue?".into());
        let report = run(
            vec![vec![asking, agent("bork-2", AgentStatus::Busy, 20)]],
            "",
        );
        let opts = WaitOptions {
            ids: vec!["bork-1".into(), "bork-2".into()],
            linked: None,
            after: None,
            timeout: Duration::from_secs(1),
        };
        assert_eq!(
            format_report(&report, &opts, false).unwrap(),
            "bork-1: waiting for input, asks: Red or blue?\n\
             Nothing new from: bork-2 (busy)\n\
             Wait for the next: bork issue wait bork-1 bork-2 --after 'bork-1=WaitingInput@20'"
        );
    }

    #[test]
    fn a_stop_comes_with_what_the_agent_reported() {
        let mut idle = agent("bork-1", AgentStatus::Idle, 20).agent;
        assert_eq!(describe(&idle), "idle, no report");

        idle.report = Some(IssueReport {
            outcome: ReportOutcome::Done,
            text: "PR is open".into(),
            at: 10,
        });
        assert_eq!(describe(&idle), "done (PR is open)");
        idle.asks = Some("Shall I merge?".into());
        assert_eq!(describe(&idle), "done (PR is open), asks: Shall I merge?");
        idle.asks = None;
        idle.status = AgentStatus::Exited;
        assert_eq!(
            describe(&idle),
            format!("{}, reported done (PR is open)", AgentStatus::Exited)
        );
    }

    #[test]
    fn nothing_to_wait_for_is_an_error() {
        let result = wait_until_stopped(
            Vec::new,
            Cursor::default(),
            Duration::from_secs(5),
            Duration::from_millis(1),
        );
        assert!(result.is_err());
    }

    #[test]
    fn a_cursor_survives_printing_and_a_mangled_one_is_refused() {
        let text = "bork-1=Idle@20,bork-2=Exited@0";
        assert_eq!(Cursor::parse(text).unwrap().to_string(), text);
        assert!(Cursor::parse("1798812177925").is_err());
    }

    #[test]
    fn timeouts_need_a_number_and_a_unit() {
        assert_eq!(parse_timeout("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_timeout("15m"), Ok(Duration::from_secs(900)));
        assert_eq!(parse_timeout("2h"), Ok(Duration::from_secs(7200)));
        for bad in ["", "m", "15", "-1m", "5é"] {
            assert!(parse_timeout(bad).is_err(), "{bad}");
        }
    }
}
