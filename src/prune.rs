//! Auto-prune mechanism for stale worktrees.
//!
//! Scans the project root for git worktree directories, classifies each by
//! safety, and removes the user's selection. The corresponding `Issue`
//! records stay on the board; only `issue.worktree` is cleared and
//! `issue.pruned_at` set.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::app::Project;
use crate::types::{Column, Issue, WorktreeStatus};

/// Selected action for a candidate worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneAction {
    Keep,
    Remove,
}

/// A single worktree directory under the project root, with enough metadata
/// for the dialog and the executor to make a decision.
#[derive(Debug, Clone)]
pub struct PruneCandidate {
    pub worktree: String,
    pub issue_id: Option<String>,
    pub issue_column: Option<Column>,
    pub status: Option<WorktreeStatus>,
    pub session_alive: bool,
    /// Current keep/remove selection, seeded with a conservative default:
    /// anything dirty, with a live session, or linked to a non-Done issue
    /// starts as `Keep`; clean Done-issue worktrees and orphans as `Remove`.
    pub action: PruneAction,
}

impl PruneCandidate {
    pub fn new(
        worktree: String,
        status: Option<WorktreeStatus>,
        issue: Option<&Issue>,
        session_alive: bool,
    ) -> Self {
        let mut candidate = PruneCandidate {
            worktree,
            issue_id: issue.map(|i| i.id.clone()),
            issue_column: issue.map(|i| i.column),
            status,
            session_alive,
            action: PruneAction::Keep,
        };
        candidate.action = candidate.default_action();
        candidate
    }

    /// `status: None` means git hasn't been asked about this worktree yet
    /// (or couldn't read it). It counts as dirty here, so a worktree whose
    /// state we don't know is never pre-selected.
    pub fn default_action(&self) -> PruneAction {
        let clean = self.status.as_ref().is_some_and(|s| s.is_clean());
        if !clean || self.session_alive {
            return PruneAction::Keep;
        }
        match self.issue_column {
            None | Some(Column::Done) => PruneAction::Remove,
            Some(_) => PruneAction::Keep,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.status.as_ref().is_some_and(|s| !s.is_clean())
    }
}

/// Discover worktree directory names directly from disk: every child
/// directory of the project root with a `.git`, except `main/` and dotdirs.
/// Mirrors the discovery rule in `external::git::GitPoller::poll`.
///
/// This is the single definition of "a prunable worktree". The dialog and
/// the auto-prune prompt both count from here rather than the git poll
/// cache, which fills one slow `git status` at a time and can lag the disk
/// by a minute on projects with hundreds of worktrees.
pub fn discover_worktree_names(project_root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(project_root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| {
            name != "main"
                && !name.starts_with('.')
                && project_root.join(name).join(".git").exists()
        })
        .collect();
    names.sort();
    names
}

/// Build the candidate list for `project`. Names come from the disk scan;
/// the live git poll cache only enriches them with dirty/session state. The
/// poller skips Done issues' worktrees and may not have reached others yet,
/// so those come back with unknown status (defaulting to Keep) for the
/// caller to fill in with [`worktree_statuses`].
pub fn scan_candidates(project: &Project) -> Vec<PruneCandidate> {
    let names = discover_worktree_names(&project.config.project_root);
    build_candidates(project, names)
}

pub fn build_candidates(project: &Project, names: Vec<String>) -> Vec<PruneCandidate> {
    names
        .into_iter()
        .map(|name| {
            let issue = project
                .issues
                .iter()
                .find(|i| i.worktree.as_deref() == Some(name.as_str()));
            let status = project
                .live
                .worktree_statuses
                .get(&name)
                .or_else(|| project.live.frozen_worktree_statuses.get(&name))
                .cloned();
            let session_alive = issue.is_some_and(|i| {
                project.is_session_alive(&i.session_name(&project.config.project_name))
            });
            PruneCandidate::new(name, status, issue, session_alive)
        })
        .collect()
}

/// A worktree selected for removal, with the issue whose plan it may hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneTarget {
    pub worktree: String,
    /// `None` for orphans, whose issue is gone.
    pub issue_id: Option<String>,
}

/// Split the current selection into worktrees that are safe to remove and
/// dirty ones the caller must refuse. Both the dialog and the CLI make this
/// same decision, so the policy lives here.
pub fn partition_selection(candidates: &[PruneCandidate]) -> (Vec<PruneTarget>, Vec<String>) {
    let mut safe = Vec::new();
    let mut dirty = Vec::new();
    for c in candidates {
        if c.action != PruneAction::Remove {
            continue;
        }
        if c.is_dirty() {
            dirty.push(c.worktree.clone());
        } else {
            safe.push(PruneTarget {
                worktree: c.worktree.clone(),
                issue_id: c.issue_id.clone(),
            });
        }
    }
    (safe, dirty)
}

/// Outcome of running prune on a single worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveOutcome {
    Removed,
    Failed(String),
    /// Kept because its plan couldn't be saved. Removing it anyway takes
    /// `force_plans`. `issue_id` is `None` for an orphan.
    PlanNotSaved {
        issue_id: Option<String>,
        error: String,
    },
}

#[derive(Debug, Clone)]
pub struct PruneResult {
    pub worktree: String,
    pub outcome: RemoveOutcome,
}

#[derive(Debug, Clone)]
pub struct PruneOutcome {
    pub results: Vec<PruneResult>,
}

impl PruneOutcome {
    pub fn removed_count(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.outcome == RemoveOutcome::Removed)
            .count()
    }

    pub fn failed_count(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.outcome != RemoveOutcome::Removed)
            .count()
    }

    /// Worktrees kept only because their plan couldn't be saved, to offer
    /// removing them anyway.
    pub fn plan_not_saved(&self) -> Vec<PruneTarget> {
        self.results
            .iter()
            .filter_map(|r| match &r.outcome {
                RemoveOutcome::PlanNotSaved { issue_id, .. } => Some(PruneTarget {
                    worktree: r.worktree.clone(),
                    issue_id: issue_id.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    pub fn removed_worktrees(&self) -> Vec<&str> {
        self.results
            .iter()
            .filter(|r| r.outcome == RemoveOutcome::Removed)
            .map(|r| r.worktree.as_str())
            .collect()
    }
}

/// Where pruned worktrees wait to be deleted, inside the container's `.bork/`
/// so the rename stays on one filesystem and no worktree scan sees them.
fn trash_dir(project_root: &Path) -> PathBuf {
    project_root.join(".bork").join("trash")
}

/// Detach each safe worktree and report each dirty one as skipped, so one
/// bad worktree never sinks the rest of the batch. Failures are also
/// appended to the project's error log.
///
/// Removing is a rename into `.bork/trash/` plus dropping git's record of
/// the worktree, so it takes the same time for a worktree of any size. The
/// files themselves are deleted by [`empty_trash`], which the caller runs
/// once the outcome is reported. Nothing is forced: a worktree with
/// modified or untracked files, a locked one, or a directory that isn't a
/// worktree of `main/` is kept.
///
/// Each worktree's issue plan is saved first. A failed save keeps the
/// worktree (`RemoveOutcome::PlanNotSaved`) unless `force_plans` is set, in
/// which case the dropped plan is logged and the worktree removed.
pub fn execute_removals(
    project_root: &Path,
    targets: &[PruneTarget],
    dirty: &[String],
    force_plans: bool,
) -> PruneOutcome {
    let main_dir = project_root.join("main");
    let outcomes = parallel_map(targets, |target| {
        remove_worktree(project_root, &main_dir, target, force_plans)
    });
    let mut results: Vec<PruneResult> = targets
        .iter()
        .zip(outcomes)
        .map(|(target, outcome)| PruneResult {
            worktree: target.worktree.clone(),
            outcome,
        })
        .collect();
    results.extend(dirty.iter().map(|name| PruneResult {
        worktree: name.clone(),
        outcome: RemoveOutcome::Failed("uncommitted changes, commit or stash first".into()),
    }));
    let outcome = PruneOutcome { results };
    log_failures(project_root, &outcome);
    outcome
}

/// Delete everything in `.bork/trash/`, including what an interrupted
/// earlier run left behind. Slow for big worktrees, so run it off the main
/// thread and after the prune outcome is reported.
pub fn empty_trash(project_root: &Path) {
    let trash = trash_dir(project_root);
    let Ok(entries) = std::fs::read_dir(&trash) else {
        return;
    };
    let paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    let errors: Vec<String> = parallel_map(&paths, |path| delete_tree(path).err())
        .into_iter()
        .flatten()
        .collect();
    crate::config::append_error_log(project_root, &errors);
}

fn delete_tree(path: &Path) -> Result<(), String> {
    let is_dir = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir(),
        // Another prune's cleanup got there first.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("prune: couldn't delete {}: {e}", path.display())),
    };
    if !is_dir {
        return std::fs::remove_file(path)
            .map_err(|e| format!("prune: couldn't delete {}: {e}", path.display()));
    }
    let removed = std::fs::remove_dir_all(path).or_else(|_| {
        // Read-only directories (Go's module cache) block their own removal.
        let _ = Command::new("chmod").args(["-R", "u+w"]).arg(path).output();
        std::fs::remove_dir_all(path)
    });
    match removed {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(format!("prune: couldn't delete {}: {e}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Save the plan, then detach one worktree.
fn remove_worktree(
    project_root: &Path,
    main_dir: &Path,
    target: &PruneTarget,
    force_plans: bool,
) -> RemoveOutcome {
    let issue_id = target.issue_id.as_deref();
    let plan_error =
        crate::issue_plan::save_before_removal(project_root, issue_id, &target.worktree).err();
    if let (Some(error), false) = (&plan_error, force_plans) {
        return RemoveOutcome::PlanNotSaved {
            issue_id: target.issue_id.clone(),
            error: error.clone(),
        };
    }

    match detach_worktree(project_root, main_dir, &target.worktree, false) {
        Ok(()) => {
            if let Some(error) = plan_error {
                crate::issue_plan::log_dropped_plan(project_root, &target.worktree, &error);
            }
            RemoveOutcome::Removed
        }
        Err(DetachError::Uncommitted) => RemoveOutcome::Failed(
            "contains modified or untracked files, commit or stash first".into(),
        ),
        Err(DetachError::Other(msg)) => RemoveOutcome::Failed(msg),
    }
}

/// Why [`detach_worktree`] kept a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DetachError {
    /// It holds modified or untracked files, which `discard_changes` would
    /// drop.
    Uncommitted,
    Other(String),
}

impl From<String> for DetachError {
    fn from(msg: String) -> Self {
        DetachError::Other(msg)
    }
}

/// What `git worktree remove` does, minus deleting the files: check the
/// worktree is clean (unless `discard_changes`, git's `--force`) and
/// unlocked, move it into the trash and drop its record under
/// `main/.git/worktrees/`. Shared by prune and archive, whose callers run
/// [`empty_trash`] afterwards.
///
/// The record is removed directly rather than with `git worktree prune`,
/// which would also drop every other worktree git can't find (all of them,
/// after the project folder was moved).
pub(crate) fn detach_worktree(
    project_root: &Path,
    main_dir: &Path,
    worktree: &str,
    discard_changes: bool,
) -> Result<(), DetachError> {
    let worktree_path = project_root.join(worktree);
    // git can't read a worktree whose links broke when the project folder
    // was moved, so repair it and look again.
    let changes = uncommitted_changes(&worktree_path).or_else(|first_err| {
        run_git_worktree(main_dir, "repair", &worktree_path).map_err(|_| first_err.clone())?;
        uncommitted_changes(&worktree_path).map_err(|_| first_err)
    })?;
    if changes && !discard_changes {
        return Err(DetachError::Uncommitted);
    }
    let record = worktree_record(main_dir, &worktree_path)?;
    if record.join("locked").exists() {
        return Err("locked, run `git worktree unlock` first".to_string().into());
    }

    let trash = trash_dir(project_root);
    std::fs::create_dir_all(&trash).map_err(|e| format!("couldn't create .bork/trash: {e}"))?;
    static TRASH_SEQ: AtomicUsize = AtomicUsize::new(0);
    let trashed = trash.join(format!(
        "{worktree}.{}.{}.{}",
        crate::app::unix_now(),
        std::process::id(),
        TRASH_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::rename(&worktree_path, &trashed).map_err(|e| format!("couldn't move it: {e}"))?;

    if let Err(e) = std::fs::remove_dir_all(&record) {
        // The worktree is gone either way. A leftover record is harmless
        // and goes with the next `git worktree prune`.
        crate::config::append_error_log(
            project_root,
            &[format!(
                "prune {worktree}: removed, but couldn't drop {}: {e}",
                record.display()
            )],
        );
    }
    Ok(())
}

/// Whether the worktree holds modified or untracked files, by the same
/// check `git worktree remove` makes.
fn uncommitted_changes(worktree_path: &Path) -> Result<bool, String> {
    let output = crate::external::git_command()
        .args(["status", "--porcelain", "--ignore-submodules=none"])
        .current_dir(worktree_path)
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    if !output.status.success() {
        return Err(first_stderr_line(&output.stderr));
    }
    Ok(!output.stdout.is_empty())
}

/// The directory under `main/.git/worktrees/` that the worktree's `.git`
/// file points at. Anything else (an independent clone, a worktree of
/// another repository) is refused: its branches may exist nowhere else.
fn worktree_record(main_dir: &Path, worktree_path: &Path) -> Result<PathBuf, String> {
    let not_ours = || "not a worktree of main/, remove it by hand".to_string();
    let dot_git = std::fs::read_to_string(worktree_path.join(".git")).map_err(|_| not_ours())?;
    let gitdir = dot_git
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .ok_or_else(not_ours)?;
    // `worktree.useRelativePaths` stores it relative to the worktree.
    let record = worktree_path
        .join(gitdir)
        .canonicalize()
        .map_err(|_| not_ours())?;
    let records = main_dir
        .join(".git")
        .join("worktrees")
        .canonicalize()
        .map_err(|_| not_ours())?;
    if record.parent() != Some(records.as_path()) {
        return Err(not_ours());
    }
    Ok(record)
}

fn run_git_worktree(main_dir: &Path, subcommand: &str, worktree_path: &Path) -> Result<(), String> {
    let output = crate::external::git_command()
        .args(["worktree", subcommand])
        .arg(worktree_path)
        .current_dir(main_dir)
        .output();

    match output {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => Err(first_stderr_line(&out.stderr)),
        Err(e) => Err(format!("failed to spawn git: {e}")),
    }
}

fn first_stderr_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .next()
        .unwrap_or("git failed")
        .trim()
        .to_string()
}

/// `git status` for each named worktree, a few at a time. Worktrees git
/// can't read are left out.
pub fn worktree_statuses(project_root: &Path, names: &[String]) -> HashMap<String, WorktreeStatus> {
    let statuses = parallel_map(names, |name| {
        crate::external::git::get_worktree_status(&project_root.join(name))
    });
    names
        .iter()
        .zip(statuses)
        .filter_map(|(name, status)| Some((name.clone(), status?)))
        .collect()
}

/// Bound on concurrent git processes and deletions during a prune.
const MAX_PARALLEL: usize = 8;

/// `items.iter().map(f)` on up to `MAX_PARALLEL` threads, in input order.
fn parallel_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = MAX_PARALLEL.min(items.len());
    if workers <= 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let mut slots: Vec<Option<R>> = items.iter().map(|_| None).collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    while let Some((index, item)) = {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        items.get(index).map(|item| (index, item))
                    } {
                        done.push((index, f(item)));
                    }
                    done
                })
            })
            .collect();
        for handle in handles {
            for (index, result) in handle.join().expect("prune worker panicked") {
                slots[index] = Some(result);
            }
        }
    });
    slots.into_iter().flatten().collect()
}

fn log_failures(project_root: &Path, outcome: &PruneOutcome) {
    let lines: Vec<String> = outcome
        .results
        .iter()
        .filter_map(|r| match &r.outcome {
            RemoveOutcome::Failed(msg) => Some(format!("prune {}: {}", r.worktree, msg)),
            RemoveOutcome::PlanNotSaved { error, .. } => Some(format!(
                "prune {}: kept, its plan couldn't be saved: {}",
                r.worktree, error
            )),
            RemoveOutcome::Removed => None,
        })
        .collect();
    crate::config::append_error_log(project_root, &lines);
}

/// Apply the result of a prune run back to the in-memory issue list. Returns
/// `true` if any issue was mutated so the caller can mark the project dirty.
pub fn apply_outcome_to_issues(issues: &mut [Issue], outcome: &PruneOutcome, now: u64) -> bool {
    let mut changed = false;
    let removed: HashSet<&str> = outcome.removed_worktrees().into_iter().collect();
    if removed.is_empty() {
        return false;
    }
    for issue in issues {
        let Some(wt) = issue.worktree.as_deref() else {
            continue;
        };
        if removed.contains(wt) {
            issue.worktree = None;
            issue.pruned_at = Some(now);
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::WorktreeStatus;

    fn candidate(
        worktree: &str,
        column: Option<Column>,
        dirty: bool,
        session_alive: bool,
    ) -> PruneCandidate {
        let status = Some(WorktreeStatus {
            staged: 0,
            unstaged: if dirty { 1 } else { 0 },
        });
        let issue = column.map(|c| {
            let mut i = make_issue("bork-1", Some(worktree));
            i.column = c;
            i
        });
        PruneCandidate::new(worktree.into(), status, issue.as_ref(), session_alive)
    }

    #[test]
    fn done_clean_no_session_defaults_remove() {
        let c = candidate("wt", Some(Column::Done), false, false);
        assert_eq!(c.action, PruneAction::Remove);
    }

    #[test]
    fn orphan_clean_defaults_remove() {
        let c = candidate("wt", None, false, false);
        assert_eq!(c.action, PruneAction::Remove);
    }

    #[test]
    fn in_progress_clean_defaults_keep() {
        let c = candidate("wt", Some(Column::InProgress), false, false);
        assert_eq!(c.action, PruneAction::Keep);
    }

    #[test]
    fn todo_clean_defaults_keep() {
        let c = candidate("wt", Some(Column::Todo), false, false);
        assert_eq!(c.action, PruneAction::Keep);
    }

    #[test]
    fn code_review_clean_defaults_keep() {
        let c = candidate("wt", Some(Column::CodeReview), false, false);
        assert_eq!(c.action, PruneAction::Keep);
    }

    #[test]
    fn dirty_always_defaults_keep() {
        let c = candidate("wt", Some(Column::Done), true, false);
        assert_eq!(c.action, PruneAction::Keep);
    }

    #[test]
    fn live_session_defaults_keep() {
        let c = candidate("wt", Some(Column::Done), false, true);
        assert_eq!(c.action, PruneAction::Keep);
    }

    #[test]
    fn discover_finds_git_dirs_excluding_main_and_hidden() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        // Real worktrees have a `.git` file; a `.git` dir (plain clone)
        // must count too. Both spellings are covered here.
        for name in ["main", "wt-b"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join(".git"), "gitdir: elsewhere").unwrap();
        }
        std::fs::create_dir_all(root.join("wt-a").join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".bork")).unwrap();
        std::fs::create_dir_all(root.join("not-a-repo")).unwrap();

        let names = discover_worktree_names(root);
        assert_eq!(names, vec!["wt-a".to_string(), "wt-b".to_string()]);
    }

    #[test]
    fn discover_missing_root_returns_empty() {
        assert!(discover_worktree_names(Path::new("/nonexistent/bork-prune-test")).is_empty());
    }

    #[test]
    fn unknown_status_defaults_keep() {
        let c = PruneCandidate::new("wt".into(), None, None, false);
        assert_eq!(c.action, PruneAction::Keep);
        assert!(!c.is_dirty());
    }

    #[test]
    fn partition_splits_safe_and_dirty_removals() {
        let clean = candidate("clean-wt", Some(Column::Done), false, false);
        let mut dirty = candidate("dirty-wt", Some(Column::Done), true, false);
        dirty.action = PruneAction::Remove;
        let mut kept = candidate("kept-wt", Some(Column::Done), false, false);
        kept.action = PruneAction::Keep;

        let (safe, dirty_names) = partition_selection(&[clean, dirty, kept]);
        assert_eq!(
            safe,
            vec![PruneTarget {
                worktree: "clean-wt".into(),
                issue_id: Some("bork-1".into()),
            }]
        );
        assert_eq!(dirty_names, vec!["dirty-wt".to_string()]);
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = crate::external::git_command()
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status;
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn execute_removals_repairs_worktrees_after_project_move() {
        let tmp = tempfile::TempDir::new().unwrap();
        let old_root = tmp.path().join("old");
        let main = old_root.join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        git(&main, &["worktree", "add", "-q", "../wt-1", "-b", "wt-1"]);
        std::fs::create_dir_all(old_root.join(".bork")).unwrap();

        let new_root = tmp.path().join("new");
        std::fs::rename(&old_root, &new_root).unwrap();

        let outcome = execute_removals(&new_root, &[orphan("wt-1")], &["wt-dirty".into()], false);
        assert_eq!(outcome.results[0].outcome, RemoveOutcome::Removed);
        assert!(!new_root.join("wt-1").exists());
        assert!(matches!(
            outcome.results[1].outcome,
            RemoveOutcome::Failed(_)
        ));

        let log = std::fs::read_to_string(new_root.join(".bork").join("errors.log")).unwrap();
        assert!(log.contains("prune wt-dirty: uncommitted changes"));
        assert!(!log.contains("wt-1"));
    }

    fn orphan(worktree: &str) -> PruneTarget {
        PruneTarget {
            worktree: worktree.into(),
            issue_id: None,
        }
    }

    fn of_issue(worktree: &str, issue_id: &str) -> PruneTarget {
        PruneTarget {
            worktree: worktree.into(),
            issue_id: Some(issue_id.into()),
        }
    }

    /// A project with worktree `demo-1-x` holding a plan that git ignores.
    fn project_with_planned_worktree() -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let main = root.join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        std::fs::write(main.join(".git/info/exclude"), ".claude/\n").unwrap();
        git(
            &main,
            &["worktree", "add", "-q", "../demo-1-x", "-b", "demo-1-x"],
        );
        std::fs::create_dir_all(root.join(".bork")).unwrap();
        std::fs::write(root.join(".bork/config.toml"), "project_name = \"demo\"\n").unwrap();
        write_plan(root, "demo-1-x", "the plan");
        tmp
    }

    use crate::issue_plan::test_support::{
        enable_backups, enable_broken_backups, saved_plan, write_plan,
    };

    #[test]
    fn prune_saves_the_plan_before_removing() {
        let project = project_with_planned_worktree();
        let root = project.path();
        enable_backups(root);

        let outcome = execute_removals(root, &[of_issue("demo-1-x", "demo-1")], &[], false);

        assert_eq!(outcome.results[0].outcome, RemoveOutcome::Removed);
        assert!(!root.join("demo-1-x").exists());
        let saved = saved_plan(root, "demo-1");
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "the plan");
    }

    #[test]
    fn prune_with_backups_off_removes_without_saving() {
        let project = project_with_planned_worktree();
        let root = project.path();

        let outcome = execute_removals(root, &[of_issue("demo-1-x", "demo-1")], &[], false);

        assert_eq!(outcome.results[0].outcome, RemoveOutcome::Removed);
        assert!(!root.join("plans").exists());
    }

    #[test]
    fn a_forced_prune_logs_a_dropped_plan_only_once_removed() {
        let project = project_with_planned_worktree();
        let root = project.path();
        enable_broken_backups(root);
        // Untracked work makes git refuse the removal.
        std::fs::write(root.join("demo-1-x/wip.txt"), "wip").unwrap();

        let outcome = execute_removals(root, &[of_issue("demo-1-x", "demo-1")], &[], true);

        assert!(matches!(
            outcome.results[0].outcome,
            RemoveOutcome::Failed(_)
        ));
        assert!(root.join("demo-1-x/.claude/planning.md").exists());
        let log = std::fs::read_to_string(root.join(".bork/errors.log")).unwrap();
        assert!(!log.contains("without saving its plan"), "{log}");
    }

    #[test]
    fn prune_keeps_the_worktree_when_the_plan_cant_be_saved() {
        let project = project_with_planned_worktree();
        let root = project.path();
        enable_broken_backups(root);

        let outcome = execute_removals(root, &[of_issue("demo-1-x", "demo-1")], &[], false);

        assert!(matches!(
            &outcome.results[0].outcome,
            RemoveOutcome::PlanNotSaved { issue_id: Some(issue_id), .. } if issue_id == "demo-1"
        ));
        assert_eq!(outcome.failed_count(), 1);
        assert_eq!(
            outcome.plan_not_saved(),
            vec![of_issue("demo-1-x", "demo-1")]
        );
        assert!(root.join("demo-1-x/.claude/planning.md").exists());

        let forced = execute_removals(root, &outcome.plan_not_saved(), &[], true);

        assert_eq!(forced.results[0].outcome, RemoveOutcome::Removed);
        assert!(!root.join("demo-1-x").exists());
        let log = std::fs::read_to_string(root.join(".bork/errors.log")).unwrap();
        assert!(log.contains("demo-1-x without saving its plan"), "{log}");
    }

    #[test]
    fn prune_saves_orphan_plans_and_keeps_orphans_it_cant_save() {
        let project = project_with_planned_worktree();
        let root = project.path();
        enable_broken_backups(root);

        let outcome = execute_removals(root, &[orphan("demo-1-x")], &[], false);
        assert!(matches!(
            &outcome.results[0].outcome,
            RemoveOutcome::PlanNotSaved { issue_id: None, .. }
        ));
        assert_eq!(outcome.plan_not_saved(), vec![orphan("demo-1-x")]);

        std::fs::remove_file(root.join("plans")).unwrap();
        let outcome = execute_removals(root, &[orphan("demo-1-x")], &[], false);
        assert_eq!(outcome.results[0].outcome, RemoveOutcome::Removed);
        let saved = root.join("plans/_orphans/demo-1-x/planning.md");
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "the plan");
    }

    fn make_issue(id: &str, worktree: Option<&str>) -> Issue {
        Issue {
            worktree: worktree.map(String::from),
            ..Issue::new(id, "t", Column::Done, crate::types::AgentKind::OpenCode)
        }
    }

    #[test]
    fn apply_outcome_clears_worktree_and_sets_pruned_at() {
        let mut issues = vec![
            make_issue("bork-1", Some("wt-1")),
            make_issue("bork-2", Some("wt-2")),
        ];
        let outcome = PruneOutcome {
            results: vec![PruneResult {
                worktree: "wt-1".into(),
                outcome: RemoveOutcome::Removed,
            }],
        };
        let changed = apply_outcome_to_issues(&mut issues, &outcome, 12345);
        assert!(changed);
        assert_eq!(issues[0].worktree, None);
        assert_eq!(issues[0].pruned_at, Some(12345));
        // Unaffected issue is unchanged.
        assert_eq!(issues[1].worktree, Some("wt-2".into()));
        assert_eq!(issues[1].pruned_at, None);
    }

    #[test]
    fn apply_outcome_skips_when_nothing_removed() {
        let mut issues = vec![make_issue("bork-1", Some("wt-1"))];
        let outcome = PruneOutcome {
            results: vec![PruneResult {
                worktree: "wt-1".into(),
                outcome: RemoveOutcome::Failed("dirty".into()),
            }],
        };
        let changed = apply_outcome_to_issues(&mut issues, &outcome, 12345);
        assert!(!changed);
        assert_eq!(issues[0].worktree, Some("wt-1".into()));
        assert_eq!(issues[0].pruned_at, None);
    }

    #[test]
    fn apply_outcome_handles_multiple_removals() {
        let mut issues = vec![
            make_issue("bork-1", Some("wt-1")),
            make_issue("bork-2", Some("wt-2")),
            make_issue("bork-3", Some("wt-3")),
        ];
        let outcome = PruneOutcome {
            results: vec![
                PruneResult {
                    worktree: "wt-1".into(),
                    outcome: RemoveOutcome::Removed,
                },
                PruneResult {
                    worktree: "wt-3".into(),
                    outcome: RemoveOutcome::Removed,
                },
                PruneResult {
                    worktree: "wt-2".into(),
                    outcome: RemoveOutcome::Failed("nope".into()),
                },
            ],
        };
        let changed = apply_outcome_to_issues(&mut issues, &outcome, 42);
        assert!(changed);
        assert_eq!(issues[0].pruned_at, Some(42));
        assert_eq!(issues[0].worktree, None);
        // Failed removal does NOT mutate the matching issue.
        assert_eq!(issues[1].pruned_at, None);
        assert_eq!(issues[1].worktree, Some("wt-2".into()));
        assert_eq!(issues[2].pruned_at, Some(42));
        assert_eq!(issues[2].worktree, None);
    }

    #[test]
    fn apply_outcome_does_not_touch_unrelated_worktree() {
        let mut issues = vec![make_issue("bork-1", Some("other-wt"))];
        let outcome = PruneOutcome {
            results: vec![PruneResult {
                worktree: "wt-1".into(),
                outcome: RemoveOutcome::Removed,
            }],
        };
        let changed = apply_outcome_to_issues(&mut issues, &outcome, 1);
        assert!(!changed);
        assert_eq!(issues[0].worktree, Some("other-wt".into()));
        assert_eq!(issues[0].pruned_at, None);
    }

    /// A project whose `main/` has one commit and a clean worktree per name.
    fn project_with_worktrees(names: &[&str]) -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let main = root.join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        for name in names {
            let path = format!("../{name}");
            git(&main, &["worktree", "add", "-q", &path, "-b", name]);
        }
        std::fs::create_dir_all(root.join(".bork")).unwrap();
        tmp
    }

    fn git_knows_worktree(root: &Path, name: &str) -> bool {
        let output = crate::external::git_command()
            .args(["worktree", "list", "--porcelain"])
            .current_dir(root.join("main"))
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.starts_with("worktree ") && line.ends_with(&format!("/{name}")))
    }

    fn trash_entries(root: &Path) -> usize {
        std::fs::read_dir(root.join(".bork/trash"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    }

    #[test]
    fn prune_moves_the_worktree_to_the_trash_and_git_forgets_it() {
        let project = project_with_worktrees(&["wt-1", "wt-2"]);
        let root = project.path();
        std::fs::create_dir_all(root.join("wt-1/target")).unwrap();
        std::fs::write(root.join("wt-1/target/big"), "build output").unwrap();
        std::fs::write(root.join("main/.git/info/exclude"), "target/\n").unwrap();

        let outcome = execute_removals(root, &[orphan("wt-1")], &[], false);

        assert_eq!(outcome.results[0].outcome, RemoveOutcome::Removed);
        assert!(!root.join("wt-1").exists());
        assert!(!git_knows_worktree(root, "wt-1"));
        assert!(git_knows_worktree(root, "wt-2"));
        assert_eq!(trash_entries(root), 1);

        empty_trash(root);
        assert_eq!(trash_entries(root), 0);
        assert!(!root.join(".bork/errors.log").exists());
    }

    #[test]
    fn empty_trash_deletes_read_only_directories() {
        use std::os::unix::fs::PermissionsExt;
        let project = project_with_worktrees(&[]);
        let root = project.path();
        let locked = root.join(".bork/trash/wt-1.1.2.3/pkg/mod");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("file"), "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

        empty_trash(root);

        assert_eq!(trash_entries(root), 0);
    }

    #[test]
    fn prune_keeps_a_locked_worktree() {
        let project = project_with_worktrees(&["wt-1"]);
        let root = project.path();
        git(&root.join("main"), &["worktree", "lock", "../wt-1"]);

        let outcome = execute_removals(root, &[orphan("wt-1")], &[], false);

        assert!(
            matches!(&outcome.results[0].outcome, RemoveOutcome::Failed(msg) if msg.contains("locked"))
        );
        assert!(root.join("wt-1").exists());
        assert!(git_knows_worktree(root, "wt-1"));
    }

    #[test]
    fn prune_keeps_an_independent_clone() {
        let project = project_with_worktrees(&[]);
        let root = project.path();
        let clone = root.join("clone");
        std::fs::create_dir_all(&clone).unwrap();
        git(&clone, &["init", "-q"]);

        let outcome = execute_removals(root, &[orphan("clone")], &[], false);

        assert!(
            matches!(&outcome.results[0].outcome, RemoveOutcome::Failed(msg) if msg.contains("not a worktree of main/"))
        );
        assert!(clone.join(".git").exists());
    }

    #[test]
    fn a_prune_after_a_project_move_leaves_kept_worktrees_repairable() {
        let project = project_with_worktrees(&["wt-1", "wt-2"]);
        let old_root = project.path().join("old");
        std::fs::create_dir(&old_root).unwrap();
        for entry in ["main", "wt-1", "wt-2", ".bork"] {
            std::fs::rename(project.path().join(entry), old_root.join(entry)).unwrap();
        }
        // Worktrees made under `project.path()` now live one level down, so
        // every link between main/ and them is stale.
        let root = old_root;

        let outcome = execute_removals(&root, &[orphan("wt-1")], &[], false);
        assert_eq!(outcome.results[0].outcome, RemoveOutcome::Removed);

        git(&root.join("main"), &["worktree", "repair", "../wt-2"]);
        git(&root.join("wt-2"), &["status"]);
    }

    #[test]
    fn worktree_statuses_reads_each_worktree_and_skips_unreadable_ones() {
        let project = project_with_worktrees(&["clean", "dirty"]);
        let root = project.path();
        std::fs::write(root.join("dirty/wip.txt"), "wip").unwrap();
        std::fs::create_dir_all(root.join("broken")).unwrap();
        std::fs::write(root.join("broken/.git"), "gitdir: /nonexistent").unwrap();

        let names: Vec<String> = ["broken", "clean", "dirty"].map(String::from).to_vec();
        let statuses = worktree_statuses(root, &names);

        assert!(statuses["clean"].is_clean());
        assert_eq!(statuses["dirty"].unstaged, 1);
        assert!(!statuses.contains_key("broken"));
    }

    #[test]
    fn many_worktrees_are_removed_in_one_run() {
        let names: Vec<String> = (0..12).map(|i| format!("wt-{i}")).collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let project = project_with_worktrees(&name_refs);
        let root = project.path();
        let targets: Vec<PruneTarget> = names.iter().map(|name| orphan(name)).collect();

        let outcome = execute_removals(root, &targets, &[], false);

        let reported: Vec<&str> = outcome
            .results
            .iter()
            .map(|r| r.worktree.as_str())
            .collect();
        assert_eq!(reported, name_refs);
        assert_eq!(outcome.removed_count(), 12);
        assert_eq!(trash_entries(root), 12);
    }

    #[test]
    fn outcome_counts_match_results() {
        let outcome = PruneOutcome {
            results: vec![
                PruneResult {
                    worktree: "a".into(),
                    outcome: RemoveOutcome::Removed,
                },
                PruneResult {
                    worktree: "b".into(),
                    outcome: RemoveOutcome::Removed,
                },
                PruneResult {
                    worktree: "d".into(),
                    outcome: RemoveOutcome::Failed("boom".into()),
                },
            ],
        };
        assert_eq!(outcome.removed_count(), 2);
        assert_eq!(outcome.failed_count(), 1);
        assert_eq!(outcome.removed_worktrees(), vec!["a", "b"]);
    }
}
