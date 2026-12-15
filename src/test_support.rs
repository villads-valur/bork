//! Fixtures shared by the unit tests. Use these instead of writing another
//! `AppConfig` literal, issue builder or `Project::new` call in a test
//! module, and change the fields a test cares about on the returned value.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::app::{App, Project};
use crate::config::{AppConfig, AppState};
use crate::external::linear::LinearIssue;
use crate::types::{AgentKind, ChecksStatus, Column, Issue, PrState, PrStatus, ReviewDecision};

/// Config for a project called `bork` rooted at `/tmp/test-bork`.
pub fn test_config() -> AppConfig {
    test_config_named("bork")
}

/// Config for a project called `name` rooted at `/tmp/test-{name}`, for
/// tests with several projects. Every setting is the built-in default, and
/// nothing is read from the config files on this machine.
pub fn test_config_named(name: &str) -> AppConfig {
    AppConfig {
        project_name: name.to_string(),
        project_root: PathBuf::from(format!("/tmp/test-{name}")),
        ..AppConfig::default()
    }
}

/// An OpenCode issue titled `Test issue {id}`.
pub fn test_issue(id: &str, column: Column) -> Issue {
    test_issue_titled(id, &format!("Test issue {id}"), column)
}

/// An OpenCode issue with its own title, for tests that search or sort by it.
pub fn test_issue_titled(id: &str, title: &str, column: Column) -> Issue {
    Issue::new(id, title, column, AgentKind::OpenCode)
}

/// A Linear issue of team `TEST`, in progress.
pub fn test_linear_issue(id: &str, identifier: &str, title: &str) -> LinearIssue {
    LinearIssue {
        id: id.to_string(),
        identifier: identifier.to_string(),
        title: title.to_string(),
        url: format!("https://linear.app/test/issue/{identifier}"),
        priority: 2,
        state_name: "In Progress".to_string(),
        team_key: "TEST".to_string(),
    }
}

/// An open, approved, green PR titled `PR #{number}` on `branch`.
pub fn test_pr(number: u32, branch: &str) -> PrStatus {
    PrStatus {
        number,
        title: format!("PR #{}", number),
        url: format!("https://github.com/test/repo/pull/{}", number),
        author: "testuser".into(),
        state: PrState::Open,
        is_draft: false,
        checks: Some(ChecksStatus::Success),
        review: Some(ReviewDecision::Approved),
        additions: 10,
        deletions: 5,
        head_branch: branch.into(),
        is_cross_repository: false,
        merge_blocker: None,
        merge_queue: None,
        unresolved_threads: 0,
        unresolved_threads_by_you: 0,
        updated_at: String::new(),
    }
}

/// App with one project (`test_config`) holding `issues`.
pub fn test_app(issues: Vec<Issue>) -> App {
    App::new(test_config(), state_with(issues))
}

/// A project (`test_config`) holding `issues`, for tests that need no `App`.
pub fn test_project(issues: Vec<Issue>) -> Project {
    Project::new(test_config(), state_with(issues))
}

const WAIT_TIMEOUT: Duration = Duration::from_secs(20);

/// Polls until `condition` holds, for tests that wait on another process
/// (a tmux pane, a spawned command). Panics after `WAIT_TIMEOUT`, naming
/// what it waited for, so a wait that never comes true fails right here
/// instead of in a later assertion.
pub fn wait_until(waiting_for: impl Fn() -> String, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out after {WAIT_TIMEOUT:?} waiting for {}",
            waiting_for()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn state_with(issues: Vec<Issue>) -> AppState {
    AppState {
        issues,
        ..AppState::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_config_differs_from_the_default_only_in_name_and_root() {
        let config = test_config_named("alpha");
        assert_eq!(config.project_name, "alpha");
        assert_eq!(config.project_root, PathBuf::from("/tmp/test-alpha"));
        assert_eq!(config.agent_kind, AgentKind::OpenCode);
        assert_eq!(config.default_prompt, None);
        assert_eq!(config.agents_allowlist, None);
        assert!(config.auto_import_reviews);
    }

    #[test]
    fn test_config_is_the_bork_project() {
        let config = test_config();
        assert_eq!(config.project_name, "bork");
        assert_eq!(config.project_root, PathBuf::from("/tmp/test-bork"));
    }

    #[test]
    fn issues_default_to_a_title_built_from_the_id() {
        let issue = test_issue("bork-1", Column::InProgress);
        assert_eq!(issue.id, "bork-1");
        assert_eq!(issue.title, "Test issue bork-1");
        assert_eq!(issue.column, Column::InProgress);
        assert_eq!(issue.agent_kind, AgentKind::OpenCode);

        let titled = test_issue_titled("bork-2", "Fix login", Column::Todo);
        assert_eq!(titled.title, "Fix login");
    }

    #[test]
    fn a_test_project_is_the_bork_project_with_its_issues_saved() {
        let issues = vec![test_issue("bork-1", Column::Todo)];
        let project = test_project(issues.clone());
        assert_eq!(project.config.project_name, "bork");
        assert_eq!(project.issues, issues);
        // Nothing to merge or save until a test changes the board.
        assert_eq!(project.base_issues, issues);
        assert!(!project.is_dirty());
    }
}
