use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{bail, Context};

use crate::agent_config;
use crate::config;
use crate::external::{git_stdout, run};
use crate::types::{Column, Issue, IssueKind};

/// Create a git worktree and register it with bork's state.json, then run
/// the project's setup script in it.
pub fn run_worktree(
    issue_id: &str,
    slug: Option<&str>,
    title: Option<&str>,
    base_branch: Option<&str>,
) -> anyhow::Result<()> {
    let config = config::load_config();
    let result = create_worktree_in(&config, issue_id, slug, title, base_branch)?;

    println!(
        "Created worktree: {}/ on branch {}",
        result.worktree_dir, result.branch_name
    );

    run_setup_in_new_worktree(&config, issue_id)
}

/// A launch runs the setup script for a worktree that exists when the agent
/// starts. One the running agent creates later gets it here, since no launch
/// follows.
fn run_setup_in_new_worktree(config: &config::AppConfig, issue_id: &str) -> anyhow::Result<()> {
    let state = config::load_state(&config.project_root);
    let Ok(issue) = crate::ops::find_issue(&state.issues, issue_id) else {
        return Ok(());
    };
    let ran = crate::external::agent::run_setup_if_due(issue, config).map_err(|error| {
        anyhow::anyhow!(
            "the worktree was created, but its setup script failed ({error}). \
             Fix it and run the script yourself, or it runs again when the issue's agent is next launched."
        )
    })?;
    if ran {
        crate::ops::with_issue(&config.project_root, issue_id, |issue| {
            issue.setup_ran = true;
            Ok(())
        })?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeResult {
    pub worktree_dir: String,
    pub branch_name: String,
}

const SLUG_MAX_LEN: usize = 48;

pub fn slugify_title(title: &str) -> String {
    let mut slug = String::new();

    for ch in title.chars().flat_map(char::to_lowercase) {
        if slug.len() >= SLUG_MAX_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }

    while slug.ends_with('-') {
        slug.pop();
    }

    if slug.is_empty() {
        "issue".to_string()
    } else {
        slug
    }
}

/// Best-effort `git fetch origin` so new branches (and `--base origin/xyz`)
/// resolve against fresh remote refs. Failure (offline, no remote) is
/// non-fatal and must never block worktree creation.
fn fetch_origin(main_dir: &Path, project_root: &Path) -> bool {
    let last_fetch = config::worktree_fetch_marker(project_root);
    if fetched_recently(&last_fetch) {
        return true;
    }
    let origin_fetched = git_stdout(main_dir, &["fetch", "origin", "--quiet"]).is_ok();
    // In a fork, main/ tracks another remote than origin. The default start
    // point is main/'s upstream, so that remote has to be fresh too.
    let tracked_fetched = match tracked_remote(main_dir) {
        Some(remote) if remote != "origin" => {
            git_stdout(main_dir, &["fetch", &remote, "--quiet"]).is_ok()
        }
        _ => origin_fetched,
    };
    if origin_fetched && tracked_fetched {
        let _ = std::fs::write(&last_fetch, "");
    }
    tracked_fetched
}

/// The remote main/'s current branch tracks, if any.
fn tracked_remote(main_dir: &Path) -> Option<String> {
    let branch = git_stdout(main_dir, &["symbolic-ref", "--short", "HEAD"]).ok()?;
    git_stdout(
        main_dir,
        &["config", "--get", &format!("branch.{branch}.remote")],
    )
    .ok()
    .filter(|remote| !remote.is_empty() && remote != ".")
}

/// A fetch this recent is fresh enough to branch from.
const FETCH_FRESH_FOR: Duration = Duration::from_secs(60);

/// Whether `fetch_origin` ran a full fetch within `FETCH_FRESH_FOR`. Callers
/// queued on the creation lock would otherwise each repeat the fetch the one
/// ahead just ran. Not git's `FETCH_HEAD`: any fetch writes that, including
/// the board's fetch of a single branch, which doesn't bring in new branches.
fn fetched_recently(last_fetch: &Path) -> bool {
    std::fs::metadata(last_fetch)
        .and_then(|file| file.modified())
        .ok()
        .and_then(|fetched_at| fetched_at.elapsed().ok())
        .is_some_and(|age| age < FETCH_FRESH_FOR)
}

/// How far main/'s branch is ahead of and behind its upstream.
struct UpstreamGap {
    upstream: String,
    ahead: u32,
    behind: u32,
}

/// `None` if main/'s branch has no upstream or git fails.
fn upstream_gap(main_dir: &Path) -> Option<UpstreamGap> {
    let upstream = git_stdout(main_dir, &["rev-parse", "--abbrev-ref", "@{upstream}"])
        .ok()
        .filter(|name| !name.is_empty())?;
    let counts = git_stdout(
        main_dir,
        &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"],
    )
    .ok()?;
    let mut counts = counts.split_whitespace().map(str::parse::<u32>);
    let ahead = counts.next()?.ok()?;
    let behind = counts.next()?.ok()?;
    Some(UpstreamGap {
        upstream,
        ahead,
        behind,
    })
}

/// The freshly fetched upstream, when main/ is only behind it, so a new
/// branch doesn't begin on stale code. `None` means start from main/'s HEAD:
/// no upstream, main/ is up to date, or it holds commits the upstream lacks.
fn fresh_start_point(main_dir: &Path) -> Option<String> {
    let gap = upstream_gap(main_dir).filter(|gap| gap.behind > 0)?;
    if gap.ahead > 0 {
        println!(
            "Warning: main has {} commit(s) that {} lacks and is {} behind it. \
             New branch will be based on the local HEAD.",
            gap.ahead, gap.upstream, gap.behind
        );
        return None;
    }
    println!(
        "main is {} commit(s) behind {}. New branch will be based on {}.",
        gap.behind, gap.upstream, gap.upstream
    );
    Some(gap.upstream)
}

/// The project's `main/` checkout, or an error saying how to get one. A
/// project can be registered without it: `bork import` restores the board
/// even when the clone fails (no access, SAML SSO not authorized).
fn require_main_repo(project_root: &Path) -> anyhow::Result<PathBuf> {
    let main_dir = project_root.join("main");
    if main_dir.join(".git").exists() {
        return Ok(main_dir);
    }
    if main_dir.exists() {
        bail!(
            "{} is not a git repo. Bork worktrees are created from the project's main/ checkout.",
            main_dir.display()
        );
    }
    bail!(
        "{} is missing, so there's nothing to create worktrees from. Clone the project's repo into it first (`git clone <url> {}`); a `bork import` whose clone failed leaves it out.",
        main_dir.display(),
        main_dir.display()
    );
}

/// Git options that write a new worktree's files with one worker per core.
/// Git checks files out one at a time by default, which takes minutes in a
/// repo with 100k+ files. A `checkout.workers` the user set is left alone.
fn parallel_checkout_args(user_set_workers: bool) -> Vec<&'static str> {
    if user_set_workers {
        return Vec::new();
    }
    vec!["-c", "checkout.workers=0"]
}

fn user_set_checkout_workers(main_dir: &Path) -> bool {
    git_stdout(main_dir, &["config", "--get", "checkout.workers"]).is_ok()
}

/// `fix/login` for `origin/fix/login`.
fn remote_branch_name(base: &str) -> Option<&str> {
    base.split_once('/').map(|(_remote, name)| name)
}

/// Leaves out a remote `base` that is already called `wanted`: the new branch
/// continues it under its own name.
fn existing_branches(main_dir: &Path, wanted: &str, base: Option<&str>) -> Vec<String> {
    let base_ref = base
        .filter(|base| remote_branch_name(base) == Some(wanted))
        .map(|base| format!("refs/remotes/{base}"));
    let refs = git_stdout(
        main_dir,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .unwrap_or_default();
    refs.lines()
        .filter(|name| Some(*name) != base_ref.as_deref())
        .filter_map(|name| {
            name.strip_prefix("refs/heads/").or_else(|| {
                let (_remote, branch) = name.strip_prefix("refs/remotes/")?.split_once('/')?;
                Some(branch)
            })
        })
        .map(str::to_string)
        .collect()
}

/// `wanted`, or the closest name to it that git can still create.
fn free_branch_name(wanted: &str, existing: &[String]) -> String {
    // Git keeps branches as files, so a branch can't also be the folder of
    // another one, and names that differ only in case clash on macOS.
    let folder_is_usable = |folder: &str| {
        existing.iter().all(|name| {
            let same_place = name
                .get(..folder.len())
                .filter(|start| start.eq_ignore_ascii_case(folder));
            match (same_place, name.as_bytes().get(folder.len())) {
                (Some(start), Some(b'/')) => start == folder,
                (Some(_), None) => false,
                _ => true,
            }
        })
    };
    let is_free = |name: &String| {
        let folder = format!("{}/", name.to_lowercase());
        !existing
            .iter()
            .any(|taken| format!("{}/", taken.to_lowercase()).starts_with(&folder))
    };

    let mut folders = wanted.match_indices('/').map(|(end, _)| &wanted[..end]);
    let name = if folders.all(folder_is_usable) {
        wanted.to_string()
    } else {
        wanted.replace('/', "-")
    };
    let numbered = (2..).map(|number| format!("{name}-{number}"));
    std::iter::once(name.clone())
        .chain(numbered)
        .find(is_free)
        .expect("the numbers don't run out")
}

pub fn create_worktree_in(
    config: &config::AppConfig,
    issue_id: &str,
    slug: Option<&str>,
    title: Option<&str>,
    base_branch: Option<&str>,
) -> anyhow::Result<WorktreeResult> {
    let state = config::load_state(&config.project_root);

    let issue = crate::ops::find_issue(&state.issues, issue_id).ok();
    if issue.is_some_and(|issue| issue.kind == IssueKind::Orchestrator) {
        bail!(
            "'{}' is an orchestrator issue; orchestrators run at the project root and have no worktree",
            issue_id
        );
    }

    let main_dir = require_main_repo(&config.project_root)?;

    let ticket = issue.and_then(Issue::ticket_identifier);
    let issue_title = title.or(issue.map(|issue| issue.title.as_str()));
    let Some(branch_slug) = slug
        .map(str::to_string)
        .or_else(|| issue_title.map(slugify_title))
    else {
        bail!(
            "Issue '{issue_id}' isn't on the board, so there's no title to name the branch after. \
             Pass a slug: `bork worktree {issue_id} <slug>`."
        );
    };

    // One at a time per project: a burst of `bork worktree` calls would
    // otherwise run that many fetches and many-core checkouts at once.
    let creation_lock = config::lock_worktree_creation(&config.project_root);

    let worktree_dir = match slug {
        Some(s) => format!("{}-{}", issue_id, s.replace('/', "-")),
        None => issue_id.to_string(),
    };
    if config.project_root.join(&worktree_dir).exists() {
        bail!(
            "Directory '{}' already exists. Use the existing worktree or remove it first.",
            worktree_dir
        );
    }

    // Refresh remote refs before branching so the new worktree isn't based on
    // a stale view of the remote.
    let fetched = fetch_origin(&main_dir, &config.project_root);
    let start_point = match base_branch {
        Some(base) => Some(base.to_string()),
        None if fetched => fresh_start_point(&main_dir),
        None => None,
    };

    // Never holds the bork issue id: the branch gets pushed as it is, and the
    // id means nothing outside this machine.
    let wanted = match ticket {
        Some(ticket) => format!("{ticket}/{branch_slug}"),
        None => branch_slug,
    };
    let existing = existing_branches(&main_dir, &wanted, base_branch);
    let branch_name = free_branch_name(&wanted, &existing);

    let worktree_path = format!("../{}", worktree_dir);
    let mut args = parallel_checkout_args(user_set_checkout_workers(&main_dir));
    args.extend(["worktree", "add", &worktree_path, "-b", &branch_name]);
    // The start point is only tracked when the branch continues it. Any other
    // branch is pushed under its own name, never onto the one it began from.
    if base_branch.and_then(remote_branch_name) != Some(branch_name.as_str()) {
        args.push("--no-track");
    }
    args.extend(start_point.as_deref());

    // `run::status`, not `git_stdout`: git's own output is shown to the user.
    run::status(
        crate::external::git_command()
            .args(&args)
            .current_dir(&main_dir),
    )
    .map_err(|error| error.into_anyhow("git worktree add failed"))?;
    drop(creation_lock);

    // On the state as it is now, not the copy loaded before the fetch and
    // `git worktree add`, so writes made meanwhile aren't lost. `find_issue`
    // ignores case: stored ids are lowercase but users may type e.g.
    // `bork worktree BORK-1` or a Linear identifier like `VIL-123`.
    crate::ops::with_state(&config.project_root, |state| {
        if let Ok(issue) = crate::ops::find_issue_mut(&mut state.issues, issue_id) {
            issue.attach_worktree(worktree_dir.to_string());
        } else if state
            .deleted_issues
            .iter()
            .any(|entry| crate::ops::same_issue_id(&entry.issue.id, issue_id))
        {
            // A second card with a deleted card's id would block its restore.
            println!(
                "Note: Issue '{}' is deleted. The worktree was created but not linked to an issue. \
                 Restore it with `bork issue restore {}`.",
                issue_id, issue_id
            );
        } else if let Some(title) = title {
            let agent_kind = agent_config::default_agent_for(config);
            let issue = Issue {
                worktree: Some(worktree_dir.to_string()),
                agent_mode: crate::ops::default_agent_mode(config, agent_kind),
                ..Issue::new(issue_id, title, Column::Todo, agent_kind)
            };
            state.issues.push(issue);
        } else {
            println!(
                "Note: Issue '{}' not found in state.json. \
                 The worktree was created but not linked to an issue. \
                 Use --title to create the issue, or create it in the bork TUI.",
                issue_id
            );
        }
        Ok(())
    })?;

    Ok(WorktreeResult {
        worktree_dir,
        branch_name,
    })
}

/// A removal that `--force` would push through: the issue's plan couldn't be
/// saved, the teardown script failed, or git refused because the worktree
/// holds uncommitted changes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForceRequired {
    /// `dirty` says whether the worktree also holds uncommitted changes,
    /// which forcing discards.
    #[error(
        "teardown_script failed (exit {code}). Fix it or re-run with --force to remove anyway."
    )]
    TeardownFailed { code: i32, dirty: bool },
    #[error("{0}")]
    Uncommitted(String),
    /// The plan couldn't be saved. Nothing else ran, so the teardown is
    /// still due: force this with `Removal::Force`, not `ForceSkipTeardown`.
    #[error("couldn't save the issue's plan ({error}). Fix it or re-run with --force to remove the worktree and lose the plan.")]
    PlanNotSaved { error: String, dirty: bool },
}

/// What a successful `remove_worktree_in` went past.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Removed {
    /// Exit code of a teardown script that failed but a forced removal ran
    /// anyway, for the caller to report.
    pub teardown_failed: Option<i32>,
}

/// How far `remove_worktree_in` pushes past a plan that can't be saved, a
/// failing teardown or a dirty worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    /// Stop at either, with a `ForceRequired` error.
    Safe,
    /// Run the teardown script, ignore its failure and a failed plan save,
    /// and discard uncommitted changes.
    Force,
    /// Skip the plan save and the teardown script, which both already ran on
    /// the attempt that stopped short (saving again could overwrite the plan
    /// with whatever the teardown left), and discard uncommitted changes.
    ForceSkipTeardown,
}

/// Remove `issue_id`'s worktree: save its plan, run the configured teardown
/// script inside it, then [`detach_worktree`] it from main/. The caller
/// runs [`empty_trash`] afterwards.
///
/// The plan is saved before the teardown can touch it, and a failed save
/// stops a safe removal before the teardown runs. A forced removal past a
/// failed save logs the lost plan.
///
/// A missing worktree directory is not an error; stale git metadata is pruned.
pub fn remove_worktree_in(
    config: &config::AppConfig,
    issue_id: &str,
    worktree_dir: &str,
    removal: Removal,
) -> anyhow::Result<Removed> {
    let force = removal != Removal::Safe;
    let main_dir = require_main_repo(&config.project_root)?;

    let worktree_path = config.project_root.join(worktree_dir);
    if !worktree_path.exists() {
        // Directory already gone; clean up any stale worktree metadata.
        // `run::status`: git exits 0 and only warns when it can't prune.
        let _ = run::status(
            crate::external::git_command()
                .args(["worktree", "prune"])
                .current_dir(&main_dir),
        );
        return Ok(Removed::default());
    }

    let plan_error = match removal {
        Removal::ForceSkipTeardown => None,
        Removal::Safe | Removal::Force => crate::issue_plan::save_before_removal(
            &config.project_root,
            Some(issue_id),
            worktree_dir,
        )
        .err(),
    };
    if !force {
        if let Some(error) = plan_error {
            return Err(ForceRequired::PlanNotSaved {
                error,
                dirty: has_uncommitted_changes(&worktree_path),
            }
            .into());
        }
    }

    let teardown_script = match removal {
        Removal::ForceSkipTeardown => None,
        Removal::Safe | Removal::Force => config.teardown_script.as_deref(),
    };
    let mut teardown_failure = None;
    if let Some(script) = teardown_script {
        // Not through `run`: the exit code is reported to the user.
        let status = Command::new("sh")
            .args(["-c", script])
            .current_dir(&worktree_path)
            .status()
            .context("Failed to run teardown_script")?;
        if !status.success() {
            teardown_failure = Some(status.code().unwrap_or(-1));
        }
    }

    if let (Some(code), false) = (teardown_failure, force) {
        return Err(ForceRequired::TeardownFailed {
            code,
            dirty: has_uncommitted_changes(&worktree_path),
        }
        .into());
    }

    match detach_worktree(&config.project_root, &main_dir, worktree_dir, force) {
        Ok(()) => {}
        Err(DetachError::Uncommitted) => {
            return Err(ForceRequired::Uncommitted(format!(
                "'{worktree_dir}' contains modified or untracked files, re-run with --force to discard them"
            ))
            .into());
        }
        Err(DetachError::Other(msg)) => bail!("{msg}"),
    }

    if let Some(error) = plan_error {
        crate::issue_plan::log_dropped_plan(&config.project_root, worktree_dir, &error);
    }
    Ok(Removed {
        teardown_failed: teardown_failure,
    })
}

/// Whether a forced removal would discard anything in `worktree_path`.
/// Assumes it would when git can't tell.
fn has_uncommitted_changes(worktree_path: &Path) -> bool {
    uncommitted_changes(worktree_path).unwrap_or(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DetachError {
    Uncommitted,
    Other(String),
}

impl From<String> for DetachError {
    fn from(msg: String) -> Self {
        DetachError::Other(msg)
    }
}

/// Inside `.bork/` so the rename stays on one filesystem and no worktree
/// scan sees the removed worktrees.
fn trash_dir(project_root: &Path) -> PathBuf {
    project_root.join(".bork").join("trash")
}

/// What `git worktree remove` does, minus deleting the files, so it takes
/// the same time for a worktree of any size: check the worktree is clean
/// (unless `discard_changes`, git's `--force`) and unlocked, move it into
/// `.bork/trash/` and drop its record under `main/.git/worktrees/`. The
/// caller runs [`empty_trash`] once it has reported the result.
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
    let removable_record = || -> Result<PathBuf, DetachError> {
        if !discard_changes && uncommitted_changes(&worktree_path)? {
            return Err(DetachError::Uncommitted);
        }
        let record = worktree_record(main_dir, &worktree_path)?;
        if !discard_changes && holds_submodules(&record) {
            return Err(
                "contains submodules, remove it with `git worktree remove --force`"
                    .to_string()
                    .into(),
            );
        }
        Ok(record)
    };
    let record = match removable_record() {
        // Moving the project folder breaks the links between main/ and its
        // worktrees, so repair this one and look again.
        Err(DetachError::Other(first_err)) => {
            repair_worktree(main_dir, &worktree_path).map_err(|_| first_err.clone())?;
            removable_record().map_err(|err| match err {
                DetachError::Uncommitted => err,
                DetachError::Other(_) => DetachError::Other(first_err),
            })?
        }
        checked => checked?,
    };
    if record.join("locked").exists() {
        return Err("locked, run `git worktree unlock` first".to_string().into());
    }

    let trash = trash_dir(project_root);
    std::fs::create_dir_all(&trash).map_err(|e| format!("couldn't create .bork/trash: {e}"))?;
    static TRASH_SEQ: AtomicUsize = AtomicUsize::new(0);
    let trashed = trash.join(format!(
        "{worktree}.{}.{}.{}",
        crate::clock::unix_now(),
        std::process::id(),
        TRASH_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::rename(&worktree_path, &trashed).map_err(|e| format!("couldn't move it: {e}"))?;

    if let Err(e) = std::fs::remove_dir_all(&record) {
        // A leftover record is harmless and goes with the next
        // `git worktree prune`.
        config::append_error_log(
            project_root,
            &[format!(
                "{worktree}: removed, but couldn't drop {}: {e}",
                record.display()
            )],
        );
    }
    Ok(())
}

/// Delete everything in `.bork/trash/`, including what an interrupted
/// earlier run left behind. Slow for big worktrees, so run it off the main
/// thread and after the removal is reported.
pub fn empty_trash(project_root: &Path) {
    // One delete at a time: two walking the same tree fail each other.
    static EMPTYING: Mutex<()> = Mutex::new(());
    let _emptying = EMPTYING.lock().unwrap_or_else(|e| e.into_inner());

    let Ok(entries) = std::fs::read_dir(trash_dir(project_root)) else {
        return;
    };
    let paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    let errors: Vec<String> = parallel_map(&paths, |path| {
        delete_tree(path)
            .err()
            .map(|e| format!("couldn't delete {}: {e}", path.display()))
    })
    .into_iter()
    .flatten()
    .collect();
    config::append_error_log(project_root, &errors);
}

fn delete_tree(path: &Path) -> std::io::Result<()> {
    let deleted = if std::fs::symlink_metadata(path)?.is_dir() {
        std::fs::remove_dir_all(path).or_else(|_| {
            // Read-only directories (Go's module cache) block their own removal.
            let _ = run::stdout(Command::new("chmod").args(["-R", "u+w"]).arg(path));
            std::fs::remove_dir_all(path)
        })
    } else {
        std::fs::remove_file(path)
    };
    match deleted {
        // Another process's cleanup got there first.
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// The same check `git worktree remove` makes.
pub(crate) fn uncommitted_changes(worktree_path: &Path) -> Result<bool, String> {
    git_stdout(
        worktree_path,
        &["status", "--porcelain", "--ignore-submodules=none"],
    )
    .map(|changes| !changes.is_empty())
    .map_err(|error| error.one_line())
}

/// `git worktree remove` refuses these too: a submodule's own commits live
/// in the record and go with it.
fn holds_submodules(record: &Path) -> bool {
    std::fs::read_dir(record.join("modules")).is_ok_and(|mut entries| entries.next().is_some())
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

fn repair_worktree(main_dir: &Path, worktree_path: &Path) -> Result<(), String> {
    let worktree = worktree_path.to_string_lossy();
    git_stdout(main_dir, &["worktree", "repair", &worktree])
        .map(drop)
        .map_err(|error| error.one_line())
}

const MAX_PARALLEL: usize = 8;

/// `items.iter().map(f)` on up to `MAX_PARALLEL` threads, in input order.
pub(crate) fn parallel_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    if items.len() <= 1 {
        return items.iter().map(f).collect();
    }
    let f = &f;
    let chunk_size = items.len().div_ceil(MAX_PARALLEL);
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(move || chunk.iter().map(f).collect::<Vec<R>>()))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("worker panicked"))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);

    fn git_in(dir: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .args(["-c", "user.email=test@test.com", "-c", "user.name=Test"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
    }

    /// Publish main/'s branch, then add `AHEAD.md` to origin from a second
    /// clone, so main/ is one commit behind once it fetches.
    fn put_origin_one_commit_ahead(tmp: &Path, main_dir: &Path) {
        git_in(main_dir, &["push", "-u", "origin", "HEAD"]);
        let other = clone_bare_to_other(tmp);
        fs::write(other.join("AHEAD.md"), "ahead").unwrap();
        git_in(&other, &["add", "."]);
        git_in(&other, &["commit", "-m", "ahead of local main"]);
        git_in(&other, &["push", "origin", "HEAD"]);
    }

    /// Clone the test project's bare repo into `{tmp}/other` and return its path.
    fn clone_bare_to_other(tmp: &Path) -> std::path::PathBuf {
        let other = tmp.join("other");
        Command::new("git")
            .args([
                "clone",
                tmp.join("bare.git").to_str().unwrap(),
                other.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        other
    }

    fn setup_test_project() -> (std::path::PathBuf, std::path::PathBuf, config::AppConfig) {
        let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let tmp = std::env::temp_dir().join(format!("bork-wt-test-{}-{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Create a bare repo and clone into main/
        let bare = tmp.join("bare.git");
        fs::create_dir_all(&bare).unwrap();
        Command::new("git")
            .args(["init", "--bare"])
            .current_dir(&bare)
            .output()
            .unwrap();

        let main_dir = tmp.join("project").join("main");
        Command::new("git")
            .args(["clone", bare.to_str().unwrap(), main_dir.to_str().unwrap()])
            .output()
            .unwrap();

        // Create an initial commit so branches can be created
        fs::write(main_dir.join("README.md"), "# test").unwrap();
        git_in(&main_dir, &["add", "."]);
        git_in(&main_dir, &["commit", "-m", "init"]);

        let project = tmp.join("project");
        write_bork_files(&project);

        let cfg = test_config(&project);

        (tmp, project, cfg)
    }

    fn write_bork_files(project: &Path) {
        let bork_dir = project.join(".bork");
        fs::create_dir_all(&bork_dir).unwrap();
        fs::write(
            bork_dir.join("config.toml"),
            "project_name = \"bork\"\nagent_kind = \"opencode\"\n",
        )
        .unwrap();
        fs::write(
            bork_dir.join("state.json"),
            r#"{"issues": [{"id": "bork-1", "title": "Test issue", "column": "InProgress", "tmux_session": null, "agent_kind": "OpenCode", "agent_mode": "Plan", "agent_status": "Stopped", "prompt": null, "worktree": null, "done_at": null}]}"#,
        )
        .unwrap();
    }

    fn test_config(project: &Path) -> config::AppConfig {
        config::AppConfig {
            project_root: project.to_path_buf(),
            ..crate::test_support::test_config()
        }
    }

    #[test]
    fn a_project_without_main_says_to_clone_it() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        write_bork_files(&project);
        let cfg = test_config(&project);

        let err = create_worktree_in(&cfg, "bork-1", Some("x"), None, None).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("main is missing"), "{message}");
        assert!(message.contains("git clone"), "{message}");
        assert!(!project.join("bork-1-x").exists());

        fs::create_dir_all(project.join("main")).unwrap();
        let err = create_worktree_in(&cfg, "bork-1", Some("x"), None, None).unwrap_err();
        assert!(format!("{err:#}").contains("is not a git repo"));
    }

    #[test]
    fn test_worktree_creates_dir_and_updates_state() {
        let (tmp, project, cfg) = setup_test_project();

        let result = create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None);
        assert!(result.is_ok(), "run_worktree failed: {:?}", result.err());

        assert!(project.join("bork-1-fix-bug").exists());
        assert!(project.join("bork-1-fix-bug/.git").exists());

        let state = config::load_state(&project);
        let issue = state.issues.iter().find(|i| i.id == "bork-1").unwrap();
        assert_eq!(issue.worktree, Some("bork-1-fix-bug".to_string()));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_worktree_creates_issue_with_title() {
        let (tmp, _project, cfg) = setup_test_project();

        let result = create_worktree_in(
            &cfg,
            "bork-2",
            Some("new-feature"),
            Some("New feature"),
            None,
        );
        assert!(result.is_ok(), "run_worktree failed: {:?}", result.err());

        let state = config::load_state(&cfg.project_root);
        let issue = state.issues.iter().find(|i| i.id == "bork-2").unwrap();
        assert_eq!(issue.title, "New feature");
        assert_eq!(issue.worktree, Some("bork-2-new-feature".to_string()));
        assert_eq!(issue.column, Column::Todo);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_worktree_with_title_does_not_reuse_a_deleted_issues_id() {
        let (tmp, project, cfg) = setup_test_project();
        crate::ops::delete_issue(&project, "bork-1").unwrap();

        let result = create_worktree_in(&cfg, "bork-1", Some("again"), Some("Again"), None);
        assert!(result.is_ok(), "run_worktree failed: {:?}", result.err());

        let state = config::load_state(&cfg.project_root);
        assert!(state.issues.iter().all(|i| i.id != "bork-1"));
        assert_eq!(state.deleted_issues.len(), 1);
        crate::ops::restore_issue(&project, "bork-1").unwrap();

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_worktree_fails_if_dir_exists() {
        let (tmp, project, cfg) = setup_test_project();

        fs::create_dir_all(project.join("bork-1-fix-bug")).unwrap();

        let result = create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("already exists"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_worktree_clears_pruned_at_on_existing_issue() {
        let (tmp, project, cfg) = setup_test_project();

        // Seed the issue with a pruned_at marker.
        let state_path = project.join(".bork/state.json");
        let seeded = r#"{"issues":[{"id":"bork-1","title":"Test","column":"Todo","agent_kind":"OpenCode","agent_mode":"Plan","prompt":null,"worktree":null,"done_at":null,"pruned_at":1700000000}]}"#;
        fs::write(&state_path, seeded).unwrap();

        let result = create_worktree_in(&cfg, "bork-1", Some("retry"), None, None);
        assert!(result.is_ok(), "run_worktree failed: {:?}", result.err());

        let state = config::load_state(&project);
        let issue = state.issues.iter().find(|i| i.id == "bork-1").unwrap();
        assert_eq!(issue.worktree, Some("bork-1-retry".to_string()));
        assert!(
            issue.pruned_at.is_none(),
            "pruned_at should clear when a worktree is reattached via CLI"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_worktree_rejects_orchestrator_issue() {
        let (tmp, project, cfg) = setup_test_project();

        let mut state = config::load_state(&project);
        state.issues[0].kind = crate::types::IssueKind::Orchestrator;
        config::save_state(&state, &project).unwrap();

        let result = create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("orchestrator"), "unexpected error: {}", err);
        assert!(!project.join("bork-1-fix-bug").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    fn branch_in(dir: &Path) -> String {
        git_stdout(dir, &["branch", "--show-current"]).unwrap()
    }

    fn link_ticket(project: &Path, identifier: &str, imported: bool) {
        let link = crate::types::LinkedLinear {
            imported,
            ..crate::types::LinkedLinear::bare(identifier)
        };
        crate::ops::attach_linear(project, "bork-1", link).unwrap();
    }

    #[test]
    fn a_branch_is_named_after_the_slug_without_the_issue_id() {
        let (tmp, project, cfg) = setup_test_project();

        let result = create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();

        assert_eq!(result.worktree_dir, "bork-1-fix-bug");
        assert_eq!(result.branch_name, "fix-bug");
        assert_eq!(branch_in(&project.join("bork-1-fix-bug")), "fix-bug");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_imported_ticket_goes_in_front_of_the_slug() {
        let (tmp, project, cfg) = setup_test_project();
        link_ticket(&project, "eng-7", false);
        link_ticket(&project, "eng-8", true);

        let result = create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();

        assert_eq!(result.worktree_dir, "bork-1-fix-bug");
        assert_eq!(branch_in(&project.join("bork-1-fix-bug")), "ENG-8/fix-bug");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn without_a_slug_the_branch_is_named_after_the_title() {
        let (tmp, project, cfg) = setup_test_project();

        create_worktree_in(&cfg, "bork-1", None, None, None).unwrap();
        assert_eq!(branch_in(&project.join("bork-1")), "test-issue");

        create_worktree_in(&cfg, "bork-2", None, Some("New thing"), None).unwrap();
        assert_eq!(branch_in(&project.join("bork-2")), "new-thing");

        let error = create_worktree_in(&cfg, "bork-9", None, None, None).unwrap_err();
        assert!(error.to_string().contains("Pass a slug"), "{error}");
        assert!(!project.join("bork-9").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn two_issues_with_the_same_slug_get_their_own_branches() {
        let (tmp, project, cfg) = setup_test_project();

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        create_worktree_in(&cfg, "bork-2", Some("fix-bug"), Some("Other"), None).unwrap();

        assert_eq!(branch_in(&project.join("bork-2-fix-bug")), "fix-bug-2");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_branch_name_is_numbered_when_it_or_a_folder_of_it_exists() {
        let name = |wanted, existing: &[&str]| {
            let existing: Vec<String> = existing.iter().map(|name| name.to_string()).collect();
            free_branch_name(wanted, &existing)
        };

        assert_eq!(name("fix", &["fixes", "main"]), "fix");
        assert_eq!(name("fix", &["fix", "fix-2"]), "fix-3");
        assert_eq!(name("fix", &["Fix"]), "fix-2");
        assert_eq!(name("feat", &["feat/search"]), "feat-2");
        assert_eq!(name("ENG-1/fix", &["fix", "ENG-12"]), "ENG-1/fix");
        assert_eq!(name("ENG-1/fix", &["ENG-1/fix"]), "ENG-1/fix-2");
    }

    #[test]
    fn a_branch_name_loses_its_folder_when_a_branch_is_in_the_way() {
        let name = |wanted, existing: &str| free_branch_name(wanted, &[existing.to_string()]);

        assert_eq!(name("ENG-1/fix", "ENG-1"), "ENG-1-fix");
        assert_eq!(name("feat/search", "feat"), "feat-search");
        assert_eq!(name("ENG-1/feat/search", "ENG-1/feat"), "ENG-1-feat-search");
        assert_eq!(
            name("ENG-1/feat/search", "ENG-1/other"),
            "ENG-1/feat/search"
        );
    }

    /// Otherwise a plain `git push` would land on the base branch's PR.
    #[test]
    fn a_numbered_name_never_lands_on_the_base_branch() {
        let (tmp, project, cfg) = setup_test_project();
        let other = clone_bare_to_other(&tmp);
        git_in(&other, &["commit", "--allow-empty", "-m", "pushed"]);
        for branch in ["login", "login-2", "release/v2"] {
            git_in(
                &other,
                &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
            );
        }

        let base = Some("origin/login-2");
        create_worktree_in(&cfg, "bork-1", Some("login"), None, base).unwrap();
        let worktree = project.join("bork-1-login");
        assert_eq!(branch_in(&worktree), "login-3");
        let upstream = git_stdout(&worktree, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
        assert!(upstream.is_err(), "login-3 pushes to {upstream:?}");

        let base = Some("origin/release/v2");
        create_worktree_in(&cfg, "bork-2", Some("release"), Some("Next"), base).unwrap();
        assert_eq!(branch_in(&project.join("bork-2-release")), "release-2");

        let _ = fs::remove_dir_all(&tmp);
    }

    /// The board only looks for worktrees directly in the project folder.
    #[test]
    fn a_slug_with_a_slash_still_gets_one_folder() {
        let (tmp, project, cfg) = setup_test_project();

        let result = create_worktree_in(&cfg, "bork-1", Some("feat/search"), None, None).unwrap();

        assert_eq!(result.worktree_dir, "bork-1-feat-search");
        assert_eq!(
            branch_in(&project.join("bork-1-feat-search")),
            "feat/search"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    /// On macOS `ENG-1/fix` would land in the folder of an older `eng-1/old`,
    /// and lose its commits from view once git packs its refs.
    #[test]
    fn a_ticket_folder_in_another_case_is_not_shared() {
        let (tmp, project, cfg) = setup_test_project();
        let main_dir = project.join("main");
        link_ticket(&project, "ENG-1", true);
        git_in(&main_dir, &["branch", "eng-1/old"]);

        create_worktree_in(&cfg, "bork-1", Some("fix"), None, None).unwrap();
        git_in(&main_dir, &["pack-refs", "--all"]);

        let worktree = project.join("bork-1-fix");
        assert_eq!(branch_in(&worktree), "ENG-1-fix");
        git_stdout(&worktree, &["rev-parse", "HEAD"]).unwrap();

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_remote_branch_keeps_its_name_only_when_it_is_the_base() {
        let (tmp, project, cfg) = setup_test_project();
        let other = clone_bare_to_other(&tmp);
        git_in(&other, &["checkout", "-b", "fix-bug"]);
        git_in(&other, &["commit", "--allow-empty", "-m", "pushed"]);
        git_in(&other, &["push", "origin", "fix-bug"]);

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        assert_eq!(branch_in(&project.join("bork-1-fix-bug")), "fix-bug-2");

        let base = Some("origin/fix-bug");
        create_worktree_in(&cfg, "bork-2", Some("fix-bug"), Some("Reopen"), base).unwrap();
        assert_eq!(branch_in(&project.join("bork-2-fix-bug")), "fix-bug");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_worktree_bases_new_branch_on_given_branch() {
        let (tmp, project, cfg) = setup_test_project();
        let main_dir = project.join("main");

        // Create a base branch with a distinct commit that doesn't exist on the
        // default branch, so we can prove the new worktree was based on it.
        git_in(&main_dir, &["checkout", "-b", "feature-base"]);
        fs::write(main_dir.join("BASE_MARKER.md"), "marker").unwrap();
        git_in(&main_dir, &["add", "."]);
        git_in(&main_dir, &["commit", "-m", "base marker"]);
        // Switch main back off the base branch so HEAD differs from it.
        git_in(&main_dir, &["checkout", "-"]);

        let result =
            create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, Some("feature-base"));
        assert!(result.is_ok(), "create failed: {:?}", result.err());

        // The new worktree should contain the marker file only present on the base.
        assert!(project.join("bork-1-fix-bug/BASE_MARKER.md").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_new_worktree_is_checked_out_in_parallel() {
        assert_eq!(parallel_checkout_args(false), ["-c", "checkout.workers=0"]);
    }

    #[test]
    fn a_checkout_workers_setting_of_the_users_is_kept() {
        let (tmp, project, cfg) = setup_test_project();
        let main_dir = project.join("main");
        git_in(&main_dir, &["config", "checkout.workers", "1"]);

        assert!(user_set_checkout_workers(&main_dir));
        assert!(parallel_checkout_args(true).is_empty());
        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        assert!(project.join("bork-1-fix-bug/README.md").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_removes_dir() {
        let (tmp, project, cfg) = setup_test_project();

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        assert!(project.join("bork-1-fix-bug").exists());

        let result = remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe);
        assert!(result.is_ok(), "remove failed: {:?}", result.err());
        assert!(!project.join("bork-1-fix-bug").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_new_worktree_starts_from_origin_when_main_is_behind_it() {
        let (tmp, project, cfg) = setup_test_project();
        let main_dir = project.join("main");

        put_origin_one_commit_ahead(&tmp, &main_dir);

        let result = create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None);
        assert!(result.is_ok(), "create failed: {:?}", result.err());
        assert!(project.join("bork-1-fix-bug/AHEAD.md").exists());
        let tracked = git_in(
            &project.join("bork-1-fix-bug"),
            &["rev-parse", "--abbrev-ref", "@{upstream}"],
        );
        assert!(
            !tracked.status.success(),
            "the new branch tracks an upstream"
        );
        assert!(!main_dir.join("AHEAD.md").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_new_worktree_in_a_fork_starts_from_the_remote_main_tracks() {
        let (tmp, project, cfg) = setup_test_project();
        let main_dir = project.join("main");

        // origin is the fork. main/ tracks a second remote, which moves on.
        let upstream = tmp.join("upstream.git");
        git_in(&tmp, &["init", "--bare", upstream.to_str().unwrap()]);
        git_in(
            &main_dir,
            &["remote", "add", "upstream", upstream.to_str().unwrap()],
        );
        git_in(&main_dir, &["push", "-u", "upstream", "HEAD"]);
        let other = tmp.join("other");
        git_in(
            &tmp,
            &["clone", upstream.to_str().unwrap(), other.to_str().unwrap()],
        );
        fs::write(other.join("AHEAD.md"), "ahead").unwrap();
        git_in(&other, &["add", "."]);
        git_in(&other, &["commit", "-m", "ahead of local main"]);
        git_in(&other, &["push", "origin", "HEAD"]);

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();

        assert!(project.join("bork-1-fix-bug/AHEAD.md").exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_fetch_from_the_last_minute_is_not_repeated() {
        let (tmp, project, cfg) = setup_test_project();
        let main_dir = project.join("main");
        git_in(&main_dir, &["push", "-u", "origin", "HEAD"]);
        create_worktree_in(&cfg, "bork-1", Some("first"), None, None).unwrap();

        // Origin moves on right after that fetch.
        put_origin_one_commit_ahead(&tmp, &main_dir);
        create_worktree_in(&cfg, "bork-1", Some("second"), None, None).unwrap();
        assert!(!project.join("bork-1-second/AHEAD.md").exists());

        // Once the last fetch is over a minute old, the next worktree fetches.
        let last_fetch = fs::File::options()
            .write(true)
            .open(config::worktree_fetch_marker(&project))
            .unwrap();
        last_fetch
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
            .unwrap();
        create_worktree_in(&cfg, "bork-1", Some("third"), None, None).unwrap();
        assert!(project.join("bork-1-third/AHEAD.md").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_single_branch_fetch_by_the_board_does_not_count_as_a_recent_fetch() {
        let (tmp, project, cfg) = setup_test_project();
        let main_dir = project.join("main");
        git_in(&main_dir, &["push", "-u", "origin", "HEAD"]);

        let other = clone_bare_to_other(&tmp);
        git_in(&other, &["checkout", "-b", "feature-remote"]);
        fs::write(other.join("REMOTE_MARKER.md"), "marker").unwrap();
        git_in(&other, &["add", "."]);
        git_in(&other, &["commit", "-m", "remote marker"]);
        git_in(&other, &["push", "origin", "feature-remote"]);

        // What the board's git poller runs: it updates FETCH_HEAD without
        // bringing in the new branch.
        let branch = git_in(&main_dir, &["symbolic-ref", "--short", "HEAD"]);
        let branch = String::from_utf8_lossy(&branch.stdout).trim().to_string();
        git_in(&main_dir, &["fetch", "--quiet", "origin", &branch]);

        create_worktree_in(
            &cfg,
            "bork-1",
            Some("fix-bug"),
            None,
            Some("origin/feature-remote"),
        )
        .unwrap();
        assert!(project.join("bork-1-fix-bug/REMOTE_MARKER.md").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_new_worktree_keeps_commits_main_has_not_pushed() {
        let (tmp, project, cfg) = setup_test_project();
        let main_dir = project.join("main");

        put_origin_one_commit_ahead(&tmp, &main_dir);
        fs::write(main_dir.join("LOCAL.md"), "local").unwrap();
        git_in(&main_dir, &["add", "."]);
        git_in(&main_dir, &["commit", "-m", "not pushed"]);

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();

        assert!(project.join("bork-1-fix-bug/LOCAL.md").exists());
        assert!(!project.join("bork-1-fix-bug/AHEAD.md").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bork_worktree_runs_the_setup_script_once_in_the_new_worktree() {
        let (tmp, project, mut cfg) = setup_test_project();
        cfg.setup_script = Some("echo ran >> .setup-log".to_string());
        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();

        run_setup_in_new_worktree(&cfg, "bork-1").unwrap();

        let log = fs::read_to_string(project.join("bork-1-fix-bug/.setup-log")).unwrap();
        assert_eq!(log, "ran\n");
        let state = config::load_state(&project);
        assert!(state.issues[0].setup_ran);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_failing_setup_script_is_reported_and_left_due() {
        let (tmp, project, mut cfg) = setup_test_project();
        cfg.setup_script = Some("exit 7".to_string());
        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();

        let err = run_setup_in_new_worktree(&cfg, "bork-1")
            .unwrap_err()
            .to_string();

        assert!(err.contains("was created"), "{err}");
        assert!(err.contains("status 7"), "{err}");
        assert!(!config::load_state(&project).issues[0].setup_ran);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_worktree_without_a_setup_script_is_not_marked_set_up() {
        let (tmp, project, cfg) = setup_test_project();
        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();

        run_setup_in_new_worktree(&cfg, "bork-1").unwrap();

        assert!(!config::load_state(&project).issues[0].setup_ran);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_worktree_succeeds_without_remote() {
        let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let tmp = std::env::temp_dir().join(format!(
            "bork-wt-test-noremote-{}-{}",
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&tmp);
        let project = tmp.join("project");
        let main_dir = project.join("main");
        fs::create_dir_all(&main_dir).unwrap();

        // Plain git init, no origin: the fetch must fail silently.
        git_in(&main_dir, &["init"]);
        fs::write(main_dir.join("README.md"), "# test").unwrap();
        git_in(&main_dir, &["add", "."]);
        git_in(&main_dir, &["commit", "-m", "init"]);
        write_bork_files(&project);
        let cfg = test_config(&project);

        let result = create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None);
        assert!(result.is_ok(), "create failed: {:?}", result.err());
        assert!(project.join("bork-1-fix-bug").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_runs_teardown_script() {
        let (tmp, project, mut cfg) = setup_test_project();
        let marker = tmp.join("teardown-ran");
        cfg.teardown_script = Some(format!("touch '{}'", marker.display()));

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe).unwrap();

        assert!(marker.exists(), "teardown_script should have run");
        assert!(!project.join("bork-1-fix-bug").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_teardown_failure_aborts() {
        let (tmp, project, mut cfg) = setup_test_project();
        cfg.teardown_script = Some("exit 1".to_string());

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();

        let err = remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe).unwrap_err();
        assert!(err.to_string().contains("teardown_script"));
        assert!(matches!(
            err.downcast_ref::<ForceRequired>(),
            Some(ForceRequired::TeardownFailed {
                code: 1,
                dirty: false
            })
        ));
        assert!(
            project.join("bork-1-fix-bug").exists(),
            "worktree should survive a failed teardown"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_teardown_failure_force_removes() {
        let (tmp, project, mut cfg) = setup_test_project();
        cfg.teardown_script = Some("exit 1".to_string());

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();

        let result = remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Force);
        assert_eq!(
            result.expect("force remove failed").teardown_failed,
            Some(1),
            "the ignored teardown failure is reported"
        );
        assert!(!project.join("bork-1-fix-bug").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_teardown_failure_reports_uncommitted_changes() {
        let (tmp, project, mut cfg) = setup_test_project();
        cfg.teardown_script = Some("exit 3".to_string());

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        fs::write(project.join("bork-1-fix-bug/dirty.txt"), "uncommitted").unwrap();

        let err = remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe).unwrap_err();
        assert_eq!(
            err.downcast_ref::<ForceRequired>(),
            Some(&ForceRequired::TeardownFailed {
                code: 3,
                dirty: true
            })
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_force_skip_teardown_does_not_rerun_the_script() {
        let (tmp, project, mut cfg) = setup_test_project();
        let marker = tmp.join("teardown-ran");
        cfg.teardown_script = Some(format!("touch '{}'", marker.display()));

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        fs::write(project.join("bork-1-fix-bug/dirty.txt"), "uncommitted").unwrap();

        let result =
            remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::ForceSkipTeardown);
        assert!(result.is_ok(), "forced remove failed: {:?}", result.err());
        assert!(!marker.exists(), "teardown_script should not have run");
        assert!(!project.join("bork-1-fix-bug").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_dirty_requires_force() {
        let (tmp, project, cfg) = setup_test_project();

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        fs::write(project.join("bork-1-fix-bug/dirty.txt"), "uncommitted").unwrap();

        let err = remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ForceRequired>(),
            Some(ForceRequired::Uncommitted(_))
        ));
        let message = err.to_string();
        assert!(
            message.contains("untracked files") && message.contains("--force"),
            "expected the reason and the way past it: {message}"
        );
        assert!(project.join("bork-1-fix-bug").exists());

        let with_force = remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Force);
        assert!(with_force.is_ok(), "force failed: {:?}", with_force.err());
        assert!(!project.join("bork-1-fix-bug").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_other_git_failures_do_not_offer_force() {
        let (tmp, project, cfg) = setup_test_project();

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        git_in(
            &project.join("main"),
            &["worktree", "lock", "../bork-1-fix-bug"],
        );

        let err = remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe).unwrap_err();
        assert!(err.downcast_ref::<ForceRequired>().is_none(), "{err}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_archive_issue_end_to_end() {
        let (tmp, project, cfg) = setup_test_project();
        let marker = tmp.join("teardown-ran");

        // archive_issue loads config from disk. Use a unique project name so
        // the derived tmux session name can never collide with (and kill) a
        // real running session.
        fs::write(
            project.join(".bork/config.toml"),
            format!(
                "project_name = \"bork-wt-test-{}\"\nagent_kind = \"opencode\"\nteardown_script = \"touch '{}'\"\n",
                std::process::id(),
                marker.display()
            ),
        )
        .unwrap();

        create_worktree_in(&cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        assert!(project.join("bork-1-fix-bug").exists());

        let report = crate::ops::archive_issue(&project, "bork-1", false).unwrap();
        assert_eq!(report.issue_id, "bork-1");
        assert_eq!(report.worktree_removed.as_deref(), Some("bork-1-fix-bug"));
        assert!(!project.join("bork-1-fix-bug").exists());
        assert!(marker.exists(), "teardown_script should have run");

        let state = config::load_state(&project);
        let issue = state.issues.iter().find(|i| i.id == "bork-1").unwrap();
        assert_eq!(issue.column, crate::types::Column::Done);
        assert!(issue.worktree.is_none());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_missing_dir_is_ok() {
        let (tmp, _project, cfg) = setup_test_project();

        let result = remove_worktree_in(&cfg, "bork-9", "bork-9-never-existed", Removal::Safe);
        assert!(result.is_ok());

        let _ = fs::remove_dir_all(&tmp);
    }

    /// A worktree for bork-1 holding a plan, which (as in real projects) git
    /// ignores.
    fn worktree_with_plan(cfg: &config::AppConfig) {
        let main_dir = cfg.project_root.join("main");
        fs::write(main_dir.join(".git/info/exclude"), ".claude/\n").unwrap();
        create_worktree_in(cfg, "bork-1", Some("fix-bug"), None, None).unwrap();
        write_plan(&cfg.project_root, "bork-1-fix-bug", "the plan");
    }

    use crate::issue_plan::plan_fixtures::{
        enable_backups, enable_broken_backups, saved_plan, write_plan,
    };

    #[test]
    fn test_remove_worktree_saves_the_plan_first() {
        let (tmp, project, cfg) = setup_test_project();
        enable_backups(&project);
        worktree_with_plan(&cfg);

        remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe).unwrap();

        assert!(!project.join("bork-1-fix-bug").exists());
        let saved = saved_plan(&project, "bork-1");
        assert_eq!(fs::read_to_string(saved).unwrap(), "the plan");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_with_backups_off_removes_without_saving() {
        let (tmp, project, cfg) = setup_test_project();
        worktree_with_plan(&cfg);

        remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe).unwrap();

        assert!(!project.join("bork-1-fix-bug").exists());
        assert!(!project.join("plans").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_failed_plan_save_stops_before_the_teardown() {
        let (tmp, project, mut cfg) = setup_test_project();
        let marker = tmp.join("teardown-ran");
        cfg.teardown_script = Some(format!("touch '{}'; rm -rf .claude", marker.display()));
        enable_broken_backups(&project);
        worktree_with_plan(&cfg);

        let err = remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe).unwrap_err();

        assert!(
            matches!(
                err.downcast_ref::<ForceRequired>(),
                Some(ForceRequired::PlanNotSaved { dirty: false, .. })
            ),
            "{err:#}"
        );
        assert!(err.to_string().contains("--force"), "{err}");
        // Keeping the worktree keeps the plan: the teardown never ran.
        assert!(!marker.exists());
        assert!(project.join("bork-1-fix-bug/.claude/planning.md").exists());

        // Forcing it runs the teardown that is still due.
        remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Force).unwrap();
        assert!(marker.exists());
        assert!(!project.join("bork-1-fix-bug").exists());
        let log = fs::read_to_string(config::error_log_path(&project)).unwrap();
        assert!(
            log.contains("bork-1-fix-bug without saving its plan"),
            "{log}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_remove_worktree_force_retry_keeps_the_pre_teardown_plan() {
        let (tmp, project, mut cfg) = setup_test_project();
        cfg.teardown_script = Some("echo changed > .claude/planning.md; exit 4".to_string());
        enable_backups(&project);
        worktree_with_plan(&cfg);

        let err = remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::Safe).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ForceRequired>(),
            Some(ForceRequired::TeardownFailed { code: 4, .. })
        ));

        remove_worktree_in(&cfg, "bork-1", "bork-1-fix-bug", Removal::ForceSkipTeardown).unwrap();

        assert!(!project.join("bork-1-fix-bug").exists());
        let saved = saved_plan(&project, "bork-1");
        assert_eq!(fs::read_to_string(saved).unwrap(), "the plan");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_fetch_makes_origin_base_resolvable() {
        let (tmp, project, cfg) = setup_test_project();

        // Push a branch to origin from a second clone. main/ has never
        // fetched it, so --base origin/feature-remote only resolves if
        // create_worktree_in fetches first.
        let other = clone_bare_to_other(&tmp);
        git_in(&other, &["checkout", "-b", "feature-remote"]);
        fs::write(other.join("REMOTE_MARKER.md"), "marker").unwrap();
        git_in(&other, &["add", "."]);
        git_in(&other, &["commit", "-m", "remote marker"]);
        git_in(&other, &["push", "origin", "feature-remote"]);

        let result = create_worktree_in(
            &cfg,
            "bork-1",
            Some("fix-bug"),
            None,
            Some("origin/feature-remote"),
        );
        assert!(result.is_ok(), "create failed: {:?}", result.err());
        assert!(project.join("bork-1-fix-bug/REMOTE_MARKER.md").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn slugify_title_uses_kebab_case() {
        assert_eq!(slugify_title("Add agent spawning!"), "add-agent-spawning");
    }

    #[test]
    fn slugify_title_collapses_separators() {
        assert_eq!(slugify_title("Fix: auth/API bug"), "fix-auth-api-bug");
    }

    #[test]
    fn slugify_title_falls_back_for_empty_slug() {
        assert_eq!(slugify_title("!!!"), "issue");
    }
}
