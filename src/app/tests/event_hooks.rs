use super::*;

fn set_status(app: &mut App, idx: usize, status: AgentStatus) {
    let session = app.project().issues[idx].session_name("bork");
    app.project_mut()
        .live
        .active_sessions
        .insert(session.clone());
    app.project_mut().live.agent_statuses.insert(
        session,
        AgentStatusInfo {
            status,
            activity: None,
            updated_at: 0,
        },
    );
}
use crate::event_hooks::HookEvent;

/// Card `bork-1` in To Do with PRs and git polled and `hooks` configured.
fn hooks_app(hooks: &[(HookEvent, &str)]) -> App {
    let mut app = test_app(vec![test_issue("bork-1", Column::Todo)]);
    let project = app.project_mut();
    mark_polled(project);
    for (event, command) in hooks {
        project.config.hooks.insert(*event, command.to_string());
    }
    app
}

fn env_of<'a>(run: &'a crate::event_hooks::HookRun, key: &str) -> Option<&'a str> {
    run.env
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.as_str())
}

fn mark_polled(project: &mut Project) {
    project.live.pr_poll_done = true;
    project.live.pr_poll_fresh = true;
    project.live.git_poll_done = true;
}

/// Link PR #7 to the card and mark it the user's own.
fn link_own_pr(app: &mut App, pr: PrStatus) {
    let project = app.project_mut();
    project.issues[0].github_pr_links.push(LinkedGithubPr {
        number: pr.number,
        imported: false,
        import_source: None,
    });
    project.live.user_prs = vec![pr];
}

#[test]
fn a_column_move_runs_card_moved_after_first_sight_runs_nothing() {
    let mut app = hooks_app(&[(HookEvent::CardMoved, "echo moved")]);
    assert!(app.project_mut().collect_hook_runs(0).is_empty());

    app.project_mut().issues[0].column = Column::InProgress;
    let runs = app.project_mut().collect_hook_runs(0);

    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run.command, "echo moved");
    assert_eq!(run.cwd, PathBuf::from("/tmp/test-bork"));
    assert_eq!(env_of(run, "BORK_EVENT"), Some("card_moved"));
    assert_eq!(env_of(run, "BORK_ISSUE_ID"), Some("bork-1"));
    assert_eq!(env_of(run, "BORK_FROM_COLUMN"), Some("To Do"));
    assert_eq!(env_of(run, "BORK_COLUMN"), Some("In Progress"));
    assert!(app.project_mut().collect_hook_runs(0).is_empty());
}

#[test]
fn the_last_sessions_cached_prs_are_not_replayed_at_startup() {
    let mut app = hooks_app(&[(HookEvent::PrMerged, "echo merged")]);
    app.project_mut().live.pr_poll_fresh = false;
    link_own_pr(&mut app, test_pr(7, "feature"));
    assert!(app.project_mut().collect_hook_runs(0).is_empty());

    // The first fresh poll finds the PR merged while bork was closed.
    app.project_mut().live.user_prs[0].state = PrState::Merged;
    app.project_mut().live.pr_poll_fresh = true;
    let at_startup = app.project_mut().collect_hook_runs(0).len();

    assert_eq!(at_startup, 0);
}

#[test]
fn a_merged_pr_runs_pr_merged_once() {
    let mut app = hooks_app(&[(HookEvent::PrMerged, "echo merged")]);
    link_own_pr(&mut app, test_pr(7, "feature"));
    app.project_mut().collect_hook_runs(0);

    app.project_mut().live.user_prs[0].state = PrState::Merged;
    let runs = app.project_mut().collect_hook_runs(0);

    assert_eq!(runs.len(), 1);
    assert_eq!(env_of(&runs[0], "BORK_PR_NUMBER"), Some("7"));
    assert!(app.project_mut().collect_hook_runs(0).is_empty());
}

#[test]
fn requested_changes_run_changes_requested_each_time_they_are_requested() {
    let mut app = hooks_app(&[(HookEvent::ChangesRequested, "echo changes")]);
    link_own_pr(&mut app, test_pr(7, "feature"));
    app.project_mut().collect_hook_runs(0);

    let mut ran = Vec::new();
    for decision in [
        crate::types::ReviewDecision::ChangesRequested,
        crate::types::ReviewDecision::ChangesRequested,
        crate::types::ReviewDecision::ReviewRequired,
        crate::types::ReviewDecision::ChangesRequested,
    ] {
        app.project_mut().live.user_prs[0].review = Some(decision);
        ran.push(app.project_mut().collect_hook_runs(0).len());
    }

    assert_eq!(ran, vec![1, 0, 0, 1]);
}

#[test]
fn needs_you_runs_once_per_reason_until_nothing_needs_you() {
    let mut app = hooks_app(&[(HookEvent::NeedsYou, "echo needs")]);
    app.project_mut().issues[0].column = Column::InProgress;
    set_status(&mut app, 0, AgentStatus::Busy);
    app.project_mut().collect_hook_runs(0);

    let mut ran = Vec::new();
    for status in [
        AgentStatus::WaitingPermission,
        AgentStatus::WaitingPermission,
        AgentStatus::Busy,
        AgentStatus::WaitingPermission,
    ] {
        set_status(&mut app, 0, status);
        let runs = app.project_mut().collect_hook_runs(0);
        if let Some(run) = runs.first() {
            assert!(env_of(run, "BORK_REASON").is_some());
        }
        ran.push(runs.len());
    }

    assert_eq!(ran, vec![1, 0, 0, 1]);
}

#[test]
fn events_without_a_command_or_with_an_empty_one_run_nothing() {
    let mut app = hooks_app(&[
        (HookEvent::PrMerged, "echo merged"),
        (HookEvent::CardMoved, ""),
    ]);
    app.project_mut().collect_hook_runs(0);

    app.project_mut().issues[0].column = Column::InProgress;

    assert!(app.project_mut().collect_hook_runs(0).is_empty());
}

#[test]
fn failing_checks_run_checks_failed_each_time_they_start_failing() {
    let mut app = hooks_app(&[(HookEvent::ChecksFailed, "echo failed")]);
    link_own_pr(&mut app, test_pr(7, "feature"));
    app.project_mut().collect_hook_runs(0);

    let mut ran = Vec::new();
    for checks in [
        crate::types::ChecksStatus::Failure,
        crate::types::ChecksStatus::Failure,
        crate::types::ChecksStatus::Success,
        crate::types::ChecksStatus::Error,
    ] {
        app.project_mut().live.user_prs[0].checks = Some(checks);
        let runs = app.project_mut().collect_hook_runs(0);
        ran.push(runs.len());
        if let Some(run) = runs.first() {
            assert_eq!(env_of(run, "BORK_PR_NUMBER"), Some("7"));
        }
    }

    assert_eq!(ran, vec![1, 0, 0, 1]);
}

#[test]
fn conflicts_run_pr_conflicting_once_per_conflict_even_behind_failing_checks() {
    use crate::types::MergeBlocker;
    let mut app = hooks_app(&[(HookEvent::PrConflicting, "echo conflicting")]);
    let mut pr = test_pr(7, "feature");
    pr.checks = Some(crate::types::ChecksStatus::Failure);
    link_own_pr(&mut app, pr);
    app.project_mut().collect_hook_runs(0);

    let mut ran = Vec::new();
    // GitHub reports UNKNOWN (Computing) after every push, which says
    // nothing about the conflict.
    for blocker in [
        Some(MergeBlocker::Conflicts),
        Some(MergeBlocker::Computing),
        Some(MergeBlocker::Conflicts),
        None,
        Some(MergeBlocker::Conflicts),
    ] {
        app.project_mut().live.user_prs[0].merge_blocker = blocker;
        ran.push(app.project_mut().collect_hook_runs(0).len());
    }

    assert_eq!(ran, vec![1, 0, 0, 0, 1]);
}

#[test]
fn an_agent_going_idle_runs_agent_finished_with_the_run_length() {
    let mut app = hooks_app(&[(HookEvent::AgentFinished, "echo done")]);
    set_status(&mut app, 0, AgentStatus::Busy);
    app.project_mut().collect_hook_runs(100);

    set_status(&mut app, 0, AgentStatus::Idle);
    let runs = app.project_mut().collect_hook_runs(160);

    assert_eq!(runs.len(), 1);
    assert_eq!(env_of(&runs[0], "BORK_RUN_SECS"), Some("60"));
}

#[test]
fn only_the_focused_project_runs_hooks_and_refocus_starts_from_first_sight() {
    let mut app = hooks_app(&[(HookEvent::CardMoved, "echo moved")]);
    app.add_background_project(test_config_named("background"), AppState::default());
    let hooks = app.projects[0].config.hooks.clone();
    let background = &mut app.projects[1];
    mark_polled(background);
    background.config.hooks = hooks;
    background.issues = vec![test_issue("background-1", Column::Todo)];
    app.focused_project = app.projects[1].id();
    assert!(crate::event_hooks::due_runs(&mut app, 0).is_empty());

    app.focused_project = app.projects[0].id();
    app.projects[1].issues[0].column = Column::InProgress;
    assert!(crate::event_hooks::due_runs(&mut app, 0).is_empty());
    app.focused_project = app.projects[1].id();

    assert!(crate::event_hooks::due_runs(&mut app, 0).is_empty());
}

#[test]
fn a_draft_marked_ready_runs_pr_ready_once_even_if_a_poll_misses_the_pr() {
    let mut app = hooks_app(&[(HookEvent::PrReady, "echo ready")]);
    let mut pr = test_pr(7, "feature");
    pr.is_draft = true;
    link_own_pr(&mut app, pr);
    app.project_mut().collect_hook_runs(0);

    let mut ran = Vec::new();
    app.project_mut().live.user_prs[0].is_draft = false;
    ran.push(app.project_mut().collect_hook_runs(0).len());
    let pr = app.project_mut().live.user_prs.remove(0);
    ran.push(app.project_mut().collect_hook_runs(0).len());
    app.project_mut().live.user_prs.push(pr);
    ran.push(app.project_mut().collect_hook_runs(0).len());

    assert_eq!(ran, vec![1, 0, 0]);
}

#[test]
fn a_pr_opened_ready_for_review_runs_pr_opened_and_pr_ready() {
    let mut app = hooks_app(&[
        (HookEvent::PrOpened, "echo opened"),
        (HookEvent::PrReady, "echo ready"),
    ]);
    app.project_mut().collect_hook_runs(0);

    link_own_pr(&mut app, test_pr(7, "feature"));
    let runs = app.project_mut().collect_hook_runs(0);

    let events: Vec<_> = runs.iter().map(|run| run.event).collect();
    assert_eq!(events, vec![HookEvent::PrOpened, HookEvent::PrReady]);
}

#[test]
fn a_review_card_runs_review_requested_when_imported_or_brought_back_but_not_at_startup() {
    let mut app = hooks_app(&[(HookEvent::ReviewRequested, "echo review")]);
    let review = |id: &str| issue_linked_to_pr(id, 7, Some(PrImportSource::ReviewRequested));
    app.project_mut().issues.push(review("bork-2"));
    let at_startup = app.project_mut().collect_hook_runs(0).len();

    app.project_mut().issues.push(review("bork-3"));
    app.project_mut()
        .issues
        .push(issue_linked_to_pr("bork-4", 8, None));
    let imported: Vec<_> = app
        .project_mut()
        .collect_hook_runs(0)
        .iter()
        .map(|run| run.issue_id.clone())
        .collect();
    app.project_mut().issues[1].column = Column::Done;
    app.project_mut().collect_hook_runs(0);
    app.project_mut().issues[1].column = Column::CodeReview;
    let brought_back = app.project_mut().collect_hook_runs(0).len();

    assert_eq!(at_startup, 0);
    assert_eq!(imported, vec!["bork-3"]);
    assert_eq!(brought_back, 1);
}

#[test]
fn an_unknown_hook_key_is_logged_once_per_config() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".bork")).unwrap();
    let mut app = hooks_app(&[(HookEvent::PrMerged, "echo merged")]);
    let project = app.project_mut();
    project.config.project_root = dir.path().to_path_buf();
    project.config.unknown_hook_keys = vec!["hooks.pr_merge".to_string()];

    project.collect_hook_runs(0);
    project.collect_hook_runs(0);

    let log = std::fs::read_to_string(crate::config::error_log_path(dir.path())).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("hooks.pr_merge names no hook event"), "{log}");
}
