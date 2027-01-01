//! `bork agent-hook <agent>`: what the Claude Code and Codex hooks run.
//!
//! Reads the hook's JSON payload on stdin and writes the session's status
//! file. A hook must never fail or print: Claude adds a hook's stdout to the
//! conversation on some events, and a non-zero exit shows up as a hook error.

use std::fs;
use std::io::Read;
use std::path::Path;

use serde_json::Value;

use crate::external::process::{BORK_ISSUE_ID_VAR, BORK_SESSION_VAR, BORK_STATUS_DIR_VAR};
use crate::text::one_line;
use crate::types::{AgentStatus, AgentStatusInfo};
use crate::{config, ops};

/// Longest prompt or reply kept in a status file, in characters. The card
/// cuts it to the width it has.
const MAX_TEXT_CHARS: usize = 200;

/// Best-effort by design: a missing env, an unreadable payload or a failed
/// write all leave the previous status in place.
pub fn run(agent: &str) {
    let (Some(status_dir), Some(session)) = (
        std::env::var_os(BORK_STATUS_DIR_VAR).filter(|v| !v.is_empty()),
        std::env::var(BORK_SESSION_VAR)
            .ok()
            .filter(|v| !v.is_empty()),
    ) else {
        return;
    };
    let mut stdin = String::new();
    if std::io::stdin().read_to_string(&mut stdin).is_err() {
        return;
    }
    let Ok(payload) = serde_json::from_str::<Value>(&stdin) else {
        return;
    };
    let status_file = Path::new(&status_dir).join(format!("{session}.json"));
    let previous = fs::read_to_string(&status_file)
        .ok()
        .and_then(|contents| serde_json::from_str::<AgentStatusInfo>(&contents).ok());
    let now_ms = crate::clock::unix_now_millis();
    let Some(status) = status_for(agent, &payload, previous.as_ref(), now_ms) else {
        return;
    };
    let _ = write_status(&status_file, &status);
    if let Ok(issue_id) = std::env::var(BORK_ISSUE_ID_VAR) {
        drop_outdated_report(&payload, Path::new(&status_dir), &issue_id);
    }
}

/// A new prompt is new work, so what the agent reported before it is over.
fn drop_outdated_report(payload: &Value, status_dir: &Path, issue_id: &str) {
    if payload.get("hook_event_name").and_then(Value::as_str) != Some("UserPromptSubmit") {
        return;
    }
    // The status dir is `<root>/.bork/agent-status`.
    let Some(root) = status_dir.parent().and_then(Path::parent) else {
        return;
    };
    let issues = config::load_state(root).issues;
    if let Ok(issue) = ops::find_issue(&issues, issue_id) {
        let _ = ops::drop_report(root, issue);
    }
}

/// Written through a temp file so the board never reads half a status.
fn write_status(status_file: &Path, status: &AgentStatusInfo) -> std::io::Result<()> {
    if let Some(dir) = status_file.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = status_file.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_string(status)?)?;
    fs::rename(&tmp, status_file)
}

/// The status a hook payload leaves the session in, or `None` to keep the
/// one it has. Claude Code and Codex share event names and payload fields.
fn status_for(
    agent: &str,
    payload: &Value,
    previous: Option<&AgentStatusInfo>,
    now_ms: u64,
) -> Option<AgentStatusInfo> {
    let text = |key: &str| payload.get(key).and_then(Value::as_str);
    let tool = text("tool_name").unwrap_or_default();
    let status = |status: AgentStatus, activity: Option<&str>| AgentStatusInfo {
        status,
        activity: activity.filter(|a| !a.is_empty()).map(str::to_string),
        prompt: None,
        reply: None,
        replied_at: None,
        updated_at: now_ms,
    };

    match text("hook_event_name")? {
        "UserPromptSubmit" => Some(status(AgentStatus::Busy, None)),
        // A started or resumed agent waits for a prompt, and saying so
        // replaces a status file left by an earlier session. A compaction
        // restarts the session in the middle of a turn.
        "SessionStart" if text("source") != Some("compact") => {
            Some(status(AgentStatus::Idle, None))
        }
        // Codex fires no Stop when you interrupt a turn.
        "Interrupt" if agent == "codex" => Some(status(AgentStatus::Idle, None)),
        "PreToolUse" => Some(match tool {
            "ExitPlanMode" | "AskUserQuestion" => waiting_on(tool, payload, now_ms),
            _ => status(AgentStatus::Busy, Some(tool)),
        }),
        // Fires when the agent stops to ask before running a tool. Claude
        // also fires it for a question or a plan, after PreToolUse.
        "PermissionRequest" => Some(waiting_on(tool, payload, now_ms)),
        // You answered, approved or denied: the agent is working again.
        "PostToolUse" => Some(status(AgentStatus::Busy, None)),
        "Stop" => {
            let message = text("last_assistant_message").filter(|m| !m.trim().is_empty());
            Some(AgentStatusInfo {
                replied_at: message.is_some().then_some(now_ms),
                reply: message.and_then(asked_question),
                ..status(AgentStatus::Idle, None)
            })
        }
        "Notification" => match text("notification_type")? {
            // Claude has been idle for about a minute. Clears a plan or
            // question dismissed with Esc, which fires no other hook, but
            // must not replace the reply `Stop` recorded.
            "idle_prompt" => {
                let already_idle = previous.is_some_and(|p| p.status == AgentStatus::Idle);
                (!already_idle).then(|| status(AgentStatus::Idle, Some("idle_prompt")))
            }
            kind @ ("elicitation_dialog" | "elicitation_url_dialog" | "agent_needs_input") => {
                Some(AgentStatusInfo {
                    prompt: text("message").and_then(|m| one_line(m, MAX_TEXT_CHARS)),
                    ..status(AgentStatus::WaitingInput, Some(kind))
                })
            }
            // `permission_prompt` carries no text; PermissionRequest
            // already recorded what is being asked.
            _ => None,
        },
        _ => None,
    }
}

/// The agent stopped on `tool` until you answer. The activity names the
/// tool: bork treats a waiting status without one as left by old hooks.
fn waiting_on(tool: &str, payload: &Value, now_ms: u64) -> AgentStatusInfo {
    let input = payload.get("tool_input");
    let (status, prompt) = match tool {
        "AskUserQuestion" => (AgentStatus::WaitingInput, input.and_then(question)),
        "ExitPlanMode" => (AgentStatus::WaitingApproval, None),
        _ => (
            AgentStatus::WaitingPermission,
            Some(match input.and_then(permission_subject) {
                Some(subject) => format!("{tool}: {subject}"),
                None => tool.to_string(),
            }),
        ),
    };
    AgentStatusInfo {
        status,
        activity: Some(if tool.is_empty() { "permission" } else { tool }.to_string()),
        prompt: prompt.and_then(|p| one_line(&p, MAX_TEXT_CHARS)),
        reply: None,
        replied_at: None,
        updated_at: now_ms,
    }
}

/// The first question of an `AskUserQuestion` call.
fn question(input: &Value) -> Option<String> {
    input
        .get("questions")?
        .as_array()?
        .iter()
        .find_map(|q| q.get("question")?.as_str())
        .map(str::to_string)
}

/// What a tool call acts on: the command, file or address in its input.
fn permission_subject(input: &Value) -> Option<String> {
    ["command", "file_path", "path", "url", "pattern", "query"]
        .iter()
        .find_map(|key| input.get(key)?.as_str())
        .filter(|subject| !subject.trim().is_empty())
        .map(str::to_string)
}

/// The question a finished turn ends on, since that is what waits on you.
/// A reply that ends on anything else is a summary, which the card doesn't
/// show, even when it asks something further up.
fn asked_question(message: &str) -> Option<String> {
    let emphasis = |c: char| matches!(c, '*' | '_' | '`');
    let line = message
        .lines()
        .map(|line| line.trim().trim_matches(emphasis))
        .rfind(|line| !line.is_empty())
        .filter(|line| line.ends_with('?'))?;
    // Keep the question mark when the line is cut.
    let question = one_line(line.trim_end_matches('?'), MAX_TEXT_CHARS - 1)?;
    Some(format!("{question}?"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_issue;
    use crate::types::{Column, ReportOutcome};
    use serde_json::json;

    const NOW: u64 = 1_700_000_000_000;

    fn claude(payload: Value) -> Option<AgentStatusInfo> {
        status_for("claude", &payload, None, NOW)
    }

    #[test]
    fn only_a_new_prompt_drops_the_report_of_earlier_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let status_dir = config::agent_status_dir(root);
        fs::create_dir_all(&status_dir).unwrap();
        let state = config::AppState {
            issues: vec![test_issue("bork-1", Column::InProgress)],
            ..Default::default()
        };
        config::save_state(&state, root).unwrap();
        ops::report_issue(root, "bork-1", ReportOutcome::Blocked, "Need the key").unwrap();
        let report = || config::load_state(root).issues[0].report.clone();

        let stop = json!({"hook_event_name": "Stop"});
        drop_outdated_report(&stop, &status_dir, "bork-1");
        assert_eq!(report().unwrap().text, "Need the key");

        let prompt = json!({"hook_event_name": "UserPromptSubmit"});
        drop_outdated_report(&prompt, &status_dir, "bork-1");
        assert_eq!(report(), None);
    }

    #[test]
    fn a_question_is_recorded_with_its_text() {
        // Claude fires PreToolUse and then PermissionRequest for a question.
        for event in ["PreToolUse", "PermissionRequest"] {
            let status = claude(json!({
                "hook_event_name": event,
                "tool_name": "AskUserQuestion",
                "tool_input": {"questions": [{
                    "question": "Which colour do you prefer,\nred or blue?",
                    "header": "Colour",
                    "options": [{"label": "Red"}, {"label": "Blue"}],
                }]},
            }))
            .unwrap();
            assert_eq!(status.status, AgentStatus::WaitingInput, "{event}");
            assert_eq!(
                status.prompt.as_deref(),
                Some("Which colour do you prefer, red or blue?"),
                "{event}"
            );
            assert_eq!(status.activity.as_deref(), Some("AskUserQuestion"));
        }
    }

    #[test]
    fn a_permission_prompt_names_the_tool_and_what_it_acts_on() {
        for (tool, input, expected) in [
            (
                "Bash",
                json!({"command": "rm -rf build", "description": "Clean"}),
                "Bash: rm -rf build",
            ),
            (
                "Edit",
                json!({"file_path": "/src/main.rs", "old_string": "a"}),
                "Edit: /src/main.rs",
            ),
            (
                "WebFetch",
                json!({"url": "https://example.com"}),
                "WebFetch: https://example.com",
            ),
            (
                "mcp__linear__save_issue",
                json!({"title": 3}),
                "mcp__linear__save_issue",
            ),
        ] {
            let status = claude(json!({
                "hook_event_name": "PermissionRequest",
                "tool_name": tool,
                "tool_input": input,
            }))
            .unwrap();
            assert_eq!(status.status, AgentStatus::WaitingPermission, "{tool}");
            assert_eq!(status.prompt.as_deref(), Some(expected), "{tool}");
            assert_eq!(status.activity.as_deref(), Some(tool));
        }
    }

    #[test]
    fn a_plan_waits_for_approval() {
        let status = claude(json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "ExitPlanMode",
            "tool_input": {"plan": "1. Do it"},
        }))
        .unwrap();
        assert_eq!(status.status, AgentStatus::WaitingApproval);
        assert_eq!(status.activity.as_deref(), Some("ExitPlanMode"));
    }

    #[test]
    fn an_ordinary_tool_call_is_busy_with_the_tool_as_activity() {
        let status = claude(json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": "ls"},
        }))
        .unwrap();
        assert_eq!(status.status, AgentStatus::Busy);
        assert_eq!(status.activity.as_deref(), Some("Bash"));
        assert_eq!(status.prompt, None);
    }

    #[test]
    fn the_agent_is_busy_again_after_a_prompt_is_answered() {
        for tool in ["AskUserQuestion", "ExitPlanMode", "Bash"] {
            let status = claude(json!({"hook_event_name": "PostToolUse", "tool_name": tool}));
            assert_eq!(status.unwrap().status, AgentStatus::Busy, "{tool}");
        }
    }

    #[test]
    fn a_finished_turn_records_its_reply_and_when() {
        let status = claude(json!({
            "hook_event_name": "Stop",
            "last_assistant_message": "Done with the refactor.\n\nTests pass.\n\nShould I open a PR?\n",
        }))
        .unwrap();
        assert_eq!(status.status, AgentStatus::Idle);
        assert_eq!(status.reply.as_deref(), Some("Should I open a PR?"));
        assert_eq!(status.replied_at, Some(NOW));
    }

    #[test]
    fn a_question_further_up_a_reply_is_not_what_it_ends_on() {
        let status = claude(json!({
            "hook_event_name": "Stop",
            "last_assistant_message": "## Why did it fail?\n\nThe socket raced. Fixed now.",
        }))
        .unwrap();
        assert_eq!(status.reply, None);
        assert_eq!(status.replied_at, Some(NOW));
    }

    #[test]
    fn a_reply_without_a_question_records_when_but_no_text() {
        let status = claude(json!({
            "hook_event_name": "Stop",
            "last_assistant_message": "Fixed the flaky test.\nIt raced on the socket.",
        }))
        .unwrap();
        assert_eq!(status.reply, None);
        assert_eq!(status.replied_at, Some(NOW));
    }

    #[test]
    fn a_question_is_found_under_markdown_emphasis_and_keeps_its_mark_when_cut() {
        assert_eq!(
            asked_question("Done.\n\n**Want me to push it?**").as_deref(),
            Some("Want me to push it?")
        );
        let long = asked_question(&format!("{}?", "why ".repeat(100))).unwrap();
        assert_eq!(long.chars().count(), MAX_TEXT_CHARS);
        assert!(long.ends_with('?'));
    }

    #[test]
    fn a_stop_without_a_message_has_no_reply() {
        for payload in [
            json!({"hook_event_name": "Stop"}),
            json!({"hook_event_name": "Stop", "last_assistant_message": null}),
            json!({"hook_event_name": "Stop", "last_assistant_message": " \n"}),
        ] {
            let status = claude(payload).unwrap();
            assert_eq!(status.status, AgentStatus::Idle);
            assert_eq!((status.reply, status.replied_at), (None, None));
        }
    }

    #[test]
    fn the_idle_reminder_keeps_the_reply_of_a_finished_turn() {
        let idle = json!({"hook_event_name": "Notification", "notification_type": "idle_prompt"});
        let finished = claude(json!({
            "hook_event_name": "Stop",
            "last_assistant_message": "All done.",
        }))
        .unwrap();
        assert_eq!(
            status_for("claude", &idle, Some(&finished), NOW + 60_000),
            None
        );

        // A plan dismissed with Esc fires nothing else, so the reminder
        // is what clears it.
        let plan = claude(json!({"hook_event_name": "PreToolUse", "tool_name": "ExitPlanMode"}));
        let cleared = status_for("claude", &idle, plan.as_ref(), NOW).unwrap();
        assert_eq!(cleared.status, AgentStatus::Idle);
    }

    #[test]
    fn notifications_only_report_a_real_question() {
        for (kind, expected) in [
            ("elicitation_dialog", Some(AgentStatus::WaitingInput)),
            ("agent_needs_input", Some(AgentStatus::WaitingInput)),
            ("permission_prompt", None),
            ("auth_success", None),
        ] {
            let status = claude(json!({
                "hook_event_name": "Notification",
                "message": "Pick a workspace",
                "notification_type": kind,
            }));
            assert_eq!(status.as_ref().map(|s| s.status), expected, "{kind}");
            if let Some(status) = status {
                assert_eq!(status.activity.as_deref(), Some(kind));
                assert_eq!(status.prompt.as_deref(), Some("Pick a workspace"));
            }
        }
    }

    #[test]
    fn a_new_prompt_clears_the_previous_reply() {
        let status = claude(json!({"hook_event_name": "UserPromptSubmit", "prompt": "go"}));
        let status = status.unwrap();
        assert_eq!(status.status, AgentStatus::Busy);
        assert_eq!((status.reply, status.replied_at), (None, None));
    }

    #[test]
    fn a_started_or_resumed_session_is_idle_but_a_compaction_changes_nothing() {
        for agent in ["claude", "codex"] {
            for source in ["startup", "resume", "clear"] {
                let start = json!({"hook_event_name": "SessionStart", "source": source});
                let status = status_for(agent, &start, None, NOW).unwrap();
                assert_eq!(status.status, AgentStatus::Idle, "{agent} {source}");
            }
            let compact = json!({"hook_event_name": "SessionStart", "source": "compact"});
            assert_eq!(status_for(agent, &compact, None, NOW), None, "{agent}");
        }
    }

    #[test]
    fn an_interrupted_codex_turn_is_idle() {
        let interrupt = json!({"hook_event_name": "Interrupt", "turn_id": "t"});
        let status = status_for("codex", &interrupt, None, NOW).unwrap();
        assert_eq!(status.status, AgentStatus::Idle);
        assert_eq!(status.replied_at, None);
    }

    #[test]
    fn unknown_events_and_payloads_leave_the_status_alone() {
        assert_eq!(claude(json!({"hook_event_name": "SessionEnd"})), None);
        assert_eq!(claude(json!({"tool_name": "Bash"})), None);
        assert_eq!(claude(json!("text")), None);
    }

    #[test]
    fn the_status_file_round_trips_through_the_board_reader() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("status").join("bork-bork-1.json");
        let status = claude(json!({
            "hook_event_name": "Stop",
            "last_assistant_message": "Ready for review?",
        }))
        .unwrap();
        write_status(&file, &status).unwrap();
        let read: AgentStatusInfo =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(read, status);
        let leftovers: Vec<_> = fs::read_dir(file.parent().unwrap()).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "no temp file left behind");
    }
}
