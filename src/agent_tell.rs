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
const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The agent reported working right after the message.
    Started,
    /// The agent was already working. It reads the message when it gets to it.
    Queued,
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
    crate::global_config::ensure_name_free(&config.project_name, &config.project_root)?;
    let state = config::load_state(project_root);
    let issue = ops::find_issue(&state.issues, issue_id)?;
    if sender.is_some_and(|sender| ops::same_issue_id(sender, &issue.id)) {
        anyhow::bail!("{} is the issue you are working on", issue.id);
    }
    let delivery = deliver(&config, issue, &message_text(message, sender)?)?;
    // The agent has something new to do, so its last report is about earlier
    // work. Not one it made in the meantime.
    if issue.report.is_some() {
        let cleared = ops::with_issue(project_root, &issue.id, |saved| {
            if saved.report == issue.report {
                saved.report = None;
            }
            Ok(())
        });
        if let Err(error) = cleared {
            eprintln!("Warning: the message was sent, but the agent's last report still counts: {error:#}");
        }
    }
    Ok(delivery)
}

fn deliver(config: &AppConfig, issue: &Issue, text: &str) -> anyhow::Result<Delivery> {
    let before = ready_agent(config, issue)?;
    mux::paste_to_agent(&before.session, text)?;
    thread::sleep(ENTER_DELAY);

    // The agent may have opened a prompt since. An Enter would answer it.
    ready_agent(config, issue)
        .map_err(|error| error.context("The message was typed but not sent"))?;
    mux::press_enter(&before.session)?;

    if matches!(before.status, AgentStatus::Busy | AgentStatus::Unknown) {
        return Ok(Delivery::Queued);
    }
    if reported_since(config, issue, &before) {
        return Ok(Delivery::Started);
    }
    // Nothing at all from the agent: the first Enter was lost, or the agent
    // exited on it without a word.
    let now = ready_agent(config, issue)
        .map_err(|error| error.context("The message was typed, but may not have been read"))?;
    if now.reported_at != before.reported_at {
        return Ok(Delivery::Started);
    }
    mux::press_enter(&before.session)?;
    if reported_since(config, issue, &before) {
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
    if !agent::provider(issue.agent_kind).reports_status() {
        anyhow::bail!(
            "{} runs {}, which doesn't report when it is at a permission prompt, so a message \
             could be taken as the answer. Type it in session {} yourself",
            issue.id,
            issue.agent_kind,
            state.session
        );
    }
    // The snapshot overlooks an exit this soon after the launch.
    if refusal(&state).is_none() && mux::agent_pane_at_a_shell(&state.session) {
        state.status = AgentStatus::Exited;
    }
    match refusal(&state) {
        Some(reason) => anyhow::bail!("{}'s agent {reason}", issue.id),
        None => Ok(state),
    }
}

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
    use crate::types::{AgentKind, Column, ReportOutcome};

    fn state(status: AgentStatus) -> AgentState {
        AgentState {
            session: "bork-bork-1".into(),
            status,
            asks: None,
            report: None,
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

    /// A project with one card, whose session is at its shell and last
    /// reported idle.
    struct Scene {
        dir: tempfile::TempDir,
        issue: String,
        session: String,
    }

    impl Scene {
        fn new(name: &str, kind: AgentKind) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let project = format!("{name}{}", std::process::id());
            let issue = format!("{project}-1");
            let session = format!("{project}-{issue}");
            std::fs::create_dir_all(config::agent_status_dir(root)).unwrap();
            std::fs::write(
                root.join(".bork/config.toml"),
                format!("project_name = \"{project}\"\n"),
            )
            .unwrap();
            let mut card = test_issue(&issue, Column::InProgress);
            card.agent_kind = kind;
            let state = config::AppState {
                issues: vec![card],
                ..Default::default()
            };
            config::save_state(&state, root).unwrap();

            mux::create_session(&session, root).unwrap();
            let scene = Self {
                dir,
                issue,
                session,
            };
            let now = crate::clock::unix_now_millis() + 1000;
            std::fs::write(
                scene.status_file(),
                format!(r#"{{"status":"Idle","updated_at":{now}}}"#),
            )
            .unwrap();
            scene
        }

        fn status_file(&self) -> std::path::PathBuf {
            config::agent_status_dir(self.dir.path()).join(format!("{}.json", self.session))
        }

        /// Runs a stand-in agent that prints "ready", then does `script`.
        fn run_agent(&self, script: &str) {
            let script = format!("echo ready\n{script}\n");
            std::fs::write(self.dir.path().join("agent.sh"), script).unwrap();
            mux::send_keys(&self.session, "sh agent.sh").unwrap();
            wait_until(
                || "the stand-in agent".into(),
                || self.screen().contains("ready"),
            );
        }

        fn screen(&self) -> String {
            mux::capture_pane_history(&self.session, 20)
        }

        fn tell(&self, message: &str) -> anyhow::Result<Delivery> {
            tell(self.dir.path(), &self.issue, message, Some("x-9"))
        }
    }

    impl Drop for Scene {
        fn drop(&mut self) {
            drop(tmux::KillOnDrop(&self.session));
        }
    }

    fn no_tmux() -> bool {
        let missing = !tmux::tmux_available();
        if missing {
            eprintln!("skipping: tmux is not installed");
        }
        missing
    }

    #[test]
    fn a_message_whose_enter_got_lost_is_sent_again() {
        if no_tmux() {
            return;
        }
        let scene = Scene::new("tell-lost", AgentKind::Claude);
        scene.run_agent(&format!(
            "read -r message\nread -r enter\n\
             printf '%s' \"$message\" > received\n\
             echo '{{\"status\":\"Busy\",\"updated_at\":9999999999999}}' > '{}'\nsleep 30",
            scene.status_file().display()
        ));

        let root = scene.dir.path();
        ops::report_issue(root, &scene.issue, ReportOutcome::Done, "PR is open").unwrap();

        assert_eq!(scene.tell("merge main").unwrap(), Delivery::Started);
        assert_eq!(config::load_state(root).issues[0].report, None);
        assert_eq!(
            std::fs::read_to_string(scene.dir.path().join("received")).unwrap(),
            "Message from the agent on x-9, not the user: merge main"
        );
    }

    #[test]
    fn nothing_is_typed_into_the_shell_of_an_agent_that_exited_right_after_its_launch() {
        if no_tmux() {
            return;
        }
        let scene = Scene::new("tell-exited", AgentKind::Claude);

        let error = format!("{:#}", scene.tell("merge main").unwrap_err());
        assert!(error.contains("has exited"), "{error}");
        assert!(!scene.screen().contains("merge main"), "{}", scene.screen());
    }

    #[test]
    fn an_agent_that_exits_on_the_message_gets_no_second_enter() {
        if no_tmux() {
            return;
        }
        let scene = Scene::new("tell-exits", AgentKind::Claude);
        scene.run_agent("read -r message");

        let error = format!("{:#}", scene.tell("merge main").unwrap_err());
        assert!(error.contains("has exited"), "{error}");
    }

    #[test]
    fn an_agent_that_never_reports_its_prompts_takes_no_message() {
        if no_tmux() {
            return;
        }
        let scene = Scene::new("tell-cursor", AgentKind::Cursor);
        scene.run_agent("read -r message");

        let error = scene.tell("merge main").unwrap_err().to_string();
        assert!(error.contains("permission prompt"), "{error}");
        assert!(!scene.screen().contains("merge main"), "{}", scene.screen());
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
