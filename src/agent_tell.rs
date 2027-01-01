//! `bork issue tell`: type a message into another issue's agent and submit it.
//!
//! What is typed lands in whatever the pane shows, so this refuses when that
//! isn't the agent's message box: a shell would run the text, and a
//! permission prompt could take it as a yes.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::agent_state::{AgentSnapshot, AgentState};
use crate::config::{self, AppConfig};
use crate::external::{agent, mux};
use crate::ops;
use crate::types::{AgentStatus, Issue};

/// An Enter right behind a long text is taken as part of the paste, which
/// leaves the message unsent in the box.
const ENTER_DELAY: Duration = Duration::from_millis(500);
/// How long an idle agent gets to report that it started on the message.
const START_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The agent reported working right after the message.
    Started,
    /// The agent was already working. It reads the message when it gets to it.
    Queued,
    /// This agent doesn't report its status, so bork can't tell.
    Unconfirmed,
}

/// Sends `message` to the agent of `issue_id`. `sender` is the issue whose
/// agent runs the command, or `None` when the user does.
pub fn tell(
    project_root: &Path,
    issue_id: &str,
    message: &str,
    sender: Option<&str>,
) -> anyhow::Result<Delivery> {
    let config = config::load_config_from(project_root);
    agent::name_is_this_projects(&config.project_name, &config.project_root)?;
    let state = config::load_state(project_root);
    let issue = ops::find_issue(&state.issues, issue_id)?;
    if sender.is_some_and(|sender| ops::same_issue_id(sender, &issue.id)) {
        anyhow::bail!("{} is the issue you are working on", issue.id);
    }
    let text = message_text(message, sender)?;

    let before = ready_agent(&config, issue)?;
    mux::paste_to_agent(&before.session, &text)?;
    thread::sleep(ENTER_DELAY);

    // The agent may have opened a prompt since. An Enter would answer it.
    ready_agent(&config, issue)
        .map_err(|error| error.context("The message was typed but not sent"))?;
    mux::press_enter(&before.session)?;

    if !agent::provider(issue.agent_kind).reports_status() {
        return Ok(Delivery::Unconfirmed);
    }
    if before.status != AgentStatus::Idle {
        return Ok(Delivery::Queued);
    }
    if reported_since(&config, issue, &before) {
        return Ok(Delivery::Started);
    }
    // Nothing at all from the agent, so the first Enter was lost and there is
    // no new prompt for this one to answer.
    mux::press_enter(&before.session)?;
    if reported_since(&config, issue, &before) {
        return Ok(Delivery::Started);
    }
    anyhow::bail!(
        "{} didn't start on the message; it may still be unsent in session {}",
        issue.id,
        before.session
    )
}

/// The message as typed. Control characters are dropped: an escape sequence
/// could end the paste early. From an agent it says so, because the receiver
/// would otherwise take it for the user.
fn message_text(message: &str, sender: Option<&str>) -> anyhow::Result<String> {
    let text: String = message
        .trim()
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    if text.is_empty() {
        anyhow::bail!("the message is empty");
    }
    Ok(match sender {
        Some(sender) => format!("Message from the agent on {sender}, not the user: {text}"),
        None => text,
    })
}

/// The issue's agent, when it can take a message.
fn ready_agent(config: &AppConfig, issue: &Issue) -> anyhow::Result<AgentState> {
    let Some(mut state) = AgentSnapshot::take(config).agent(issue) else {
        anyhow::bail!("{} is a todo card, which has no agent", issue.id);
    };
    if mux::agent_pane_at_a_shell(&state.session) {
        state.status = AgentStatus::Exited;
    }
    match refusal(&state) {
        Some(reason) => anyhow::bail!("{}'s agent {reason}", issue.id),
        None => Ok(state),
    }
}

/// Why the agent can't take a message now.
fn refusal(state: &AgentState) -> Option<String> {
    match state.status {
        AgentStatus::Idle | AgentStatus::Busy | AgentStatus::Error => None,
        // Busy without a word for a long time: most likely a long run.
        AgentStatus::Unknown if state.reported_at.is_some() => None,
        AgentStatus::Unknown => Some(
            "hasn't reported a status yet. It may still be starting; if this lasts, \
             run `bork install` and restart it"
                .to_string(),
        ),
        AgentStatus::Stopped => Some("isn't running. Open the card on the board first".to_string()),
        AgentStatus::Exited => Some(format!(
            "has exited, leaving a shell in session {}",
            state.session
        )),
        AgentStatus::WaitingInput
        | AgentStatus::WaitingPermission
        | AgentStatus::WaitingApproval => {
            let asks = match &state.asks {
                Some(asks) => format!(" ({asks})"),
                None => String::new(),
            };
            Some(format!(
                "is stopped: {}{asks}. Answer that in session {} first, since a message could be taken as the answer",
                state.status, state.session
            ))
        }
    }
}

fn reported_since(config: &AppConfig, issue: &Issue, before: &AgentState) -> bool {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        let reported = AgentSnapshot::take(config)
            .agent(issue)
            .is_some_and(|now| now.reported_at != before.reported_at);
        if reported || Instant::now() >= deadline {
            return reported;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external::tmux;
    use crate::test_support::{test_issue, wait_until};
    use crate::types::Column;

    fn state(status: AgentStatus) -> AgentState {
        AgentState {
            session: "bork-bork-1".into(),
            status,
            asks: None,
            reported_at: Some(1),
            replied: true,
            session_age_secs: Some(60),
        }
    }

    #[test]
    fn only_an_agent_at_its_message_box_takes_a_message() {
        for (status, takes_it) in [
            (AgentStatus::Idle, true),
            (AgentStatus::Busy, true),
            (AgentStatus::Error, true),
            (AgentStatus::Unknown, true),
            (AgentStatus::WaitingInput, false),
            (AgentStatus::WaitingPermission, false),
            (AgentStatus::WaitingApproval, false),
            (AgentStatus::Stopped, false),
            (AgentStatus::Exited, false),
        ] {
            assert_eq!(refusal(&state(status)).is_none(), takes_it, "{status:?}");
        }

        let mut silent = state(AgentStatus::Unknown);
        silent.reported_at = None;
        assert!(refusal(&silent).is_some());
    }

    /// A stand-in agent that takes the message but ignores the first Enter
    /// after it, and reports working once it sees another.
    #[test]
    fn a_message_whose_enter_got_lost_is_sent_again() {
        if !tmux::tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = format!("tell{}", std::process::id());
        let session = format!("{project}-{project}-1");
        let status_dir = config::agent_status_dir(root);
        std::fs::create_dir_all(&status_dir).unwrap();
        let write = |path: std::path::PathBuf, text: String| std::fs::write(path, text).unwrap();
        write(
            root.join(".bork/config.toml"),
            format!("project_name = \"{project}\"\n"),
        );
        let state = config::AppState {
            issues: vec![test_issue(&format!("{project}-1"), Column::InProgress)],
            ..Default::default()
        };
        config::save_state(&state, root).unwrap();

        mux::create_session(&session, root).unwrap();
        let _cleanup = tmux::KillOnDrop(&session);
        let status_file = status_dir.join(format!("{session}.json"));
        write(
            status_file.clone(),
            format!(
                r#"{{"status":"Idle","updated_at":{}}}"#,
                crate::clock::unix_now_millis() + 1000
            ),
        );
        write(
            root.join("agent.sh"),
            format!(
                "echo ready\nread -r message\nread -r enter\n\
                 printf '%s' \"$message\" > received\n\
                 echo '{{\"status\":\"Busy\",\"updated_at\":9999999999999}}' > '{}'\nsleep 30\n",
                status_file.display()
            ),
        );
        mux::send_keys(&session, "sh agent.sh").unwrap();
        wait_until(
            || "the stand-in agent".into(),
            || mux::capture_pane_history(&session, 20).contains("ready"),
        );

        let delivery = tell(root, &format!("{project}-1"), "merge main", Some("x-9")).unwrap();
        assert_eq!(delivery, Delivery::Started);
        assert_eq!(
            std::fs::read_to_string(root.join("received")).unwrap(),
            "Message from the agent on x-9, not the user: merge main"
        );
    }

    #[test]
    fn a_refusal_says_what_the_agent_asks() {
        let mut waiting = state(AgentStatus::WaitingPermission);
        waiting.asks = Some("Bash: rm -rf build".into());
        let reason = refusal(&waiting).unwrap();
        assert!(reason.contains("Bash: rm -rf build"), "{reason}");
    }

    #[test]
    fn a_message_from_an_agent_names_its_sender() {
        assert_eq!(
            message_text("merge main", Some("bork-9")).unwrap(),
            "Message from the agent on bork-9, not the user: merge main"
        );
        assert_eq!(message_text(" merge main\n", None).unwrap(), "merge main");
    }

    #[test]
    fn a_message_keeps_its_lines_but_no_escape_sequences() {
        assert_eq!(
            message_text("one\ntwo\x1b[201~\x03", None).unwrap(),
            "one\ntwo[201~"
        );
        assert!(message_text(" \x1b ", None).is_err());
    }
}
