use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use crate::clock::unix_now;
use crate::external::hooks;
use crate::external::run;
use crate::external::tmux::{self, BORK_TUI_SESSION};
use crate::external::{gh_command, git_command, git_stdout, process};
use crate::global_config;

pub const CHECK_INTERVAL_SECS: u64 = 6 * 60 * 60; // 6 hours

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UpdateCache {
    last_check: u64,
    update_available: bool,
}

/// Outcome of a single GitHub query. `Failed` means we couldn't determine the
/// answer (no embedded commit, no `gh`, network error, etc.) and the cache
/// must be left alone so we retry next time instead of suppressing the banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckResult {
    UpToDate,
    UpdateAvailable,
    Failed,
}

fn cache_path() -> PathBuf {
    global_config::global_config_dir().join("update_check.json")
}

fn load_cache() -> UpdateCache {
    std::fs::read_to_string(cache_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_cache(cache: &UpdateCache) {
    let path = cache_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
    let _ = std::fs::write(&path, serde_json::to_string(cache).unwrap_or_default());
}

/// Modification time of the cache file as a unix timestamp (seconds).
/// Returns 0 if the file doesn't exist yet. Cheap stat call; safe to poll often.
pub fn cache_mtime_secs() -> u64 {
    std::fs::metadata(cache_path())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// True if the most recent successful check found an update.
pub fn cached_update_available() -> bool {
    load_cache().update_available
}

/// A command's trimmed output, or `None` when it printed nothing.
fn non_empty(s: String) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

fn resolve_source_repo() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("failed to determine executable path")?;
    let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);

    let mut dir = resolved.parent();
    while let Some(d) = dir {
        if d.join("Cargo.toml").exists() {
            return Ok(d.to_path_buf());
        }
        dir = d.parent();
    }

    bail!(
        "Could not find source repository. \
         bork update requires a source install (symlink from cargo build)."
    )
}

/// The git commit this binary was built from. Prefers the value embedded by
/// `build.rs`; if that's empty (build.rs couldn't reach git), falls back to
/// `git rev-parse HEAD` in the resolved source repo. Memoized for the session.
fn current_commit() -> Option<String> {
    static CACHED: OnceLock<Option<String>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            if let Some(embedded) = non_empty(env!("BORK_GIT_COMMIT").to_string()) {
                return Some(embedded);
            }

            let repo = resolve_source_repo().ok()?;
            git_stdout(&repo, &["rev-parse", "HEAD"])
                .ok()
                .and_then(non_empty)
        })
        .clone()
}

fn github_repo() -> Option<&'static str> {
    let repo = env!("BORK_GITHUB_REPO").trim();
    (!repo.is_empty()).then_some(repo)
}

/// Query GitHub for the current `main` HEAD sha.
fn fetch_remote_head_sha(repo: &str) -> Option<String> {
    let endpoint = format!("repos/{repo}/commits/main");
    run::stdout(gh_command().args(["api", &endpoint, "--jq", ".sha"]))
        .ok()
        .and_then(non_empty)
}

/// Returns how many commits `main` on GitHub is ahead of `local_sha`.
/// Returns `None` on any error (gh not available, network issue, sha unknown to GitHub).
fn fetch_commits_behind(repo: &str, local_sha: &str) -> Option<u32> {
    let endpoint = format!("repos/{repo}/compare/{local_sha}...main");
    run::stdout(gh_command().args(["api", &endpoint, "--jq", ".ahead_by"]))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Compare the running binary's commit against `origin/main` on GitHub.
/// Returns the verdict plus the local sha. `Failed` on any error so callers
/// can preserve the previous cache.
///
/// Uses a directional compare (`compare/{local}...main`) instead of simple SHA
/// equality so that dev builds that are ahead of or diverged from main do not
/// produce false-positive `UpdateAvailable` results.
fn run_check() -> (CheckResult, Option<String>) {
    let local = current_commit();
    let behind = local
        .as_deref()
        .and_then(|sha| fetch_commits_behind(github_repo()?, sha));
    (check_result(behind), local)
}

/// The verdict for a count of commits `main` is ahead by. `None` means the
/// count couldn't be fetched.
fn check_result(commits_behind: Option<u32>) -> CheckResult {
    match commits_behind {
        Some(0) => CheckResult::UpToDate,
        Some(_) => CheckResult::UpdateAvailable,
        None => CheckResult::Failed,
    }
}

/// Periodic check used by the background worker. Honours the cache TTL and
/// only writes the cache on success - failed checks leave the previous result
/// intact and don't bump `last_check`, so we retry on the next interval.
pub fn check_for_update() -> bool {
    let cache = load_cache();
    let now = unix_now();

    if now.saturating_sub(cache.last_check) < CHECK_INTERVAL_SECS {
        return cache.update_available;
    }

    let (result, _) = run_check();
    let available = match result {
        CheckResult::UpdateAvailable => true,
        CheckResult::UpToDate => false,
        CheckResult::Failed => return cache.update_available,
    };

    save_cache(&UpdateCache {
        last_check: now,
        update_available: available,
    });
    available
}

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

/// `bork update --check` entry point. Bypasses the cache, prints both shas,
/// and writes the result back so a running TUI picks it up via the cache mtime
/// poller.
pub fn run_check_command() -> anyhow::Result<()> {
    let (result, local) = run_check();

    if matches!(result, CheckResult::UpToDate | CheckResult::UpdateAvailable) {
        save_cache(&UpdateCache {
            last_check: unix_now(),
            update_available: matches!(result, CheckResult::UpdateAvailable),
        });
    }

    // Fetch the remote SHA separately for display (run_check uses the compare
    // API which doesn't return the remote sha directly).
    let remote = github_repo().and_then(fetch_remote_head_sha);

    let local_str = local.as_deref().map(short_sha).unwrap_or("unknown");
    let remote_str = remote.as_deref().map(short_sha).unwrap_or("unknown");
    let repo = github_repo().unwrap_or("(unknown repo)");

    println!("Repo:           {repo}");
    println!("Current build:  {local_str}");
    println!("Latest on main: {remote_str}");
    println!();

    match result {
        CheckResult::UpToDate => {
            println!("Up to date.");
            Ok(())
        }
        CheckResult::UpdateAvailable => {
            println!("Update available. Run `bork update` to upgrade.");
            Ok(())
        }
        CheckResult::Failed => bail!(
            "Could not determine update status. Ensure `gh` is installed and authenticated, \
             and that this binary was built from a git checkout."
        ),
    }
}

/// Path to the single-instance PID file written by `lock::acquire_lock`.
fn pid_file_path() -> PathBuf {
    global_config::global_config_dir().join("bork.pid")
}

/// Kill the bork TUI process recorded in `~/.config/bork/bork.pid` (if any) and
/// tear down the `bork-tui` tmux wrapper session, so the next `bork` launch
/// starts fresh on the rebuilt binary.
///
/// Best-effort: any failure here is logged but doesn't abort the update.
fn stop_running_instance() {
    let pid_path = pid_file_path();
    let Ok(contents) = std::fs::read_to_string(&pid_path) else {
        return;
    };
    let Some(pid) = parse_pid(&contents) else {
        // Corrupt PID file - remove it so the next launch isn't blocked.
        let _ = std::fs::remove_file(&pid_path);
        return;
    };

    // Don't shoot ourselves in the foot.
    if pid as u32 == std::process::id() {
        return;
    }

    if process::process_alive(pid) {
        println!("Stopping running bork (PID {pid})...");

        // SIGTERM triggers the handler in lock.rs which sets SIGNAL_RECEIVED;
        // the main loop polls that flag and exits cleanly, dropping the flock
        // and removing the PID file. A stuck process is killed after the grace.
        process::terminate_pids(&[pid], process::TERM_GRACE);
    }

    // The file is still there when the process crashed without releasing the
    // lock, was killed (release_lock didn't run), or recreated it.
    let _ = std::fs::remove_file(&pid_path);

    // Tear down the tmux wrapper session that hosts the TUI. Errors are
    // ignored: an already gone session is the desired state.
    let _ = tmux::kill_session(BORK_TUI_SESSION);
}

/// The PID in a PID file. Only a positive number is one: to `kill`, 0 means
/// our own process group and a negative number a whole group (-1: every
/// process we may signal), so a corrupt file must never reach it.
fn parse_pid(contents: &str) -> Option<i32> {
    contents.trim().parse().ok().filter(|pid| *pid > 0)
}

/// Count commits on `origin/main` not reachable from `from`. Returns `None` if
/// the rev-list call fails (e.g. unknown SHA), so callers can fall back.
fn count_commits_behind_origin(repo: &Path, from: &str) -> Option<u32> {
    let range = format!("{from}..origin/main");
    git_stdout(repo, &["rev-list", &range, "--count"])
        .ok()?
        .parse()
        .ok()
}

/// Read `origin/main`'s SHA via local git. `None` if the ref isn't resolvable.
fn local_origin_main_sha(repo: &Path) -> Option<String> {
    git_stdout(repo, &["rev-parse", "origin/main"])
        .ok()
        .and_then(non_empty)
}

/// Run one step of the update with its output shown to the user.
fn run_step(command: &mut Command, what: &str) -> anyhow::Result<()> {
    run::shown_status(command).map_err(|error| error.into_anyhow(&format!("{what} failed")))
}

pub fn run_update() -> anyhow::Result<()> {
    let repo = resolve_source_repo()?;
    let current = env!("CARGO_PKG_VERSION");
    let build_sha = current_commit();
    println!("Current version: v{current}");
    println!("Source: {}", repo.display());
    if let Some(sha) = &build_sha {
        println!("Build commit:    {}", short_sha(sha));
    }
    println!();

    stop_running_instance();

    println!("Fetching latest...");
    run_step(
        git_command()
            .args(["fetch", "origin", "main", "--quiet"])
            .current_dir(&repo),
        "git fetch",
    )?;

    // Compare the *installed binary's* build commit against origin/main, not
    // the source worktree's HEAD. HEAD can equal or run ahead of origin/main
    // (squash-merged PRs, local commits, feature-branch worktrees) while the
    // actually-running binary is still stale. Falls back to HEAD if the build
    // SHA isn't available in the local source repo.
    let compare_from = build_sha.as_deref().unwrap_or("HEAD");
    let behind = count_commits_behind_origin(&repo, compare_from)
        .or_else(|| count_commits_behind_origin(&repo, "HEAD"))
        .context("failed to check for updates")?;

    if behind == 0 {
        if let Some(sha) = local_origin_main_sha(&repo) {
            println!("origin/main:     {}", short_sha(&sha));
        }
        println!("Already up to date (v{current}).");
        // The binary may have been rebuilt without `bork update`.
        hooks::refresh_skills();
        return Ok(());
    }

    println!("{behind} new commit(s) available. Pulling...");
    println!();

    run_step(
        git_command()
            .args(["pull", "origin", "main"])
            .current_dir(&repo),
        "git pull",
    )?;

    println!();
    println!("Building...");
    println!();

    run_step(
        Command::new("cargo")
            .args(["build", "--release"])
            .current_dir(&repo),
        "cargo build",
    )?;

    // Mark the cache as checked now with no update pending. Using unix_now()
    // as last_check prevents the background worker in a running TUI session
    // from immediately re-checking (and re-showing the banner) just because
    // last_check was reset to 0. The worker will re-check after CHECK_INTERVAL_SECS,
    // by which point the user should have restarted bork with the new binary.
    save_cache(&UpdateCache {
        last_check: unix_now(),
        update_available: false,
    });

    // The skills are embedded in the binary, so the new one has to write them.
    println!();
    if let Err(error) = run_step(
        Command::new(repo.join("target/release/bork")).args(["install", "--skills"]),
        "updating bork's skills",
    ) {
        eprintln!("Warning: {error}. Run `bork install --skills` to try again.");
    }

    println!();
    println!("Updated to latest. Restart bork to use the new version.");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_positive_number_is_a_pid() {
        assert_eq!(parse_pid("4242\n"), Some(4242));
        for corrupt in ["0", "-1", "-4242", "", "abc", "12 34"] {
            assert_eq!(parse_pid(corrupt), None, "{corrupt:?}");
        }
    }

    #[test]
    fn the_verdict_follows_the_commit_count() {
        assert_eq!(check_result(Some(0)), CheckResult::UpToDate);
        assert_eq!(check_result(Some(3)), CheckResult::UpdateAvailable);
        assert_eq!(check_result(None), CheckResult::Failed);
    }

    #[test]
    fn empty_command_output_is_no_answer() {
        assert_eq!(non_empty(" abc123\n".into()), Some("abc123".into()));
        assert_eq!(non_empty("\n".into()), None);
    }

    #[test]
    fn stopping_ends_the_recorded_process_and_removes_its_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        global_config::with_test_config_home(dir.path(), || {
            let mut child = Command::new("sleep").arg("30").spawn().unwrap();
            let pid = child.id() as i32;
            let pid_path = pid_file_path();
            std::fs::create_dir_all(pid_path.parent().unwrap()).unwrap();
            std::fs::write(&pid_path, format!("{pid}\n")).unwrap();
            // Reap the child as it exits: a zombie still counts as alive.
            let reaper = std::thread::spawn(move || child.wait());

            stop_running_instance();

            assert!(reaper.join().unwrap().is_ok());
            assert!(!process::process_alive(pid));
            assert!(!pid_path.exists());
        });
    }

    #[test]
    fn a_stale_or_corrupt_pid_file_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        global_config::with_test_config_home(dir.path(), || {
            let pid_path = pid_file_path();
            std::fs::create_dir_all(pid_path.parent().unwrap()).unwrap();
            for contents in [i32::MAX.to_string(), "0".into(), "not a pid".into()] {
                std::fs::write(&pid_path, &contents).unwrap();
                stop_running_instance();
                assert!(!pid_path.exists(), "{contents:?}");
            }
        });
    }
}
