use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::error::AppError;

/// Name of the tmux session that wraps the bork TUI. Dedicated so it can't
/// collide with project names.
pub const BORK_TUI_SESSION: &str = "bork-tui";

pub fn is_inside_tmux() -> bool {
    std::env::var("TMUX").is_ok()
}

pub enum EnsureResult {
    AlreadyInside,
    Wrapped { exit_code: i32 },
}

/// If we're not inside tmux, create/attach a project-scoped session that runs bork.
/// Returns Wrapped when the outer process should exit (the real bork is running inside tmux).
pub fn ensure_bork_session(project_name: &str) -> Result<EnsureResult, AppError> {
    if is_inside_tmux() {
        return Ok(EnsureResult::AlreadyInside);
    }

    // Verify tmux is installed
    tmux()
        .arg("-V")
        .output()
        .map_err(|_| AppError::Tmux("tmux is not installed".to_string()))?;

    let session_name = project_name;

    // If the session exists but the pane process is dead (e.g. after a crash
    // or battery death), kill the stale session so we can recreate it cleanly.
    if session_exists(session_name) && !is_pane_alive(session_name) {
        let _ = kill_session(session_name);
    }

    if !session_exists(session_name) {
        let exe = std::env::current_exe()
            .map_err(|e| AppError::Tmux(format!("could not determine executable path: {e}")))?;

        let status = tmux()
            .args([
                "new-session",
                "-d",
                "-s",
                session_name,
                "-n",
                session_name,
                exe.to_str().unwrap_or("bork"),
            ])
            .stderr(Stdio::null())
            .status()
            .map_err(|e| {
                AppError::Tmux(format!("failed to create session '{session_name}': {e}"))
            })?;

        if !status.success() {
            return Err(AppError::Tmux(format!(
                "failed to create session '{session_name}'"
            )));
        }

        // Hide the tmux status bar so our ratatui footer is the only chrome
        set_option(session_name, "status", "off");

        // Forward terminal title changes to the outer terminal (e.g. Ghostty tab title)
        set_option(session_name, "set-titles", "on");
        set_option(session_name, "set-titles-string", "#{pane_title}");

        configure_extended_keys(session_name);

        // Ctrl+q (scoped to this tmux server, not the user's outer tmux):
        // an agent session detaches back to the board, while the board gets
        // the key itself so it can close a modal or ask before closing.
        let _ = tmux()
            .args([
                "bind-key",
                "-n",
                "C-q",
                "if-shell",
                "-F",
                &board_session_condition(session_name),
                "send-keys C-q",
                "detach-client",
            ])
            .stderr(Stdio::null())
            .status();
    }

    // Verify the session is alive. If the inner bork crashed (e.g. lock
    // contention), the session may already be gone.
    if !session_exists(session_name) {
        return Err(AppError::Tmux(format!(
            "bork failed to start inside tmux session '{session_name}'. \
             Check .bork/bork.pid for a stale lock file."
        )));
    }

    // Attach to the session (blocks until user detaches)
    let status = tmux()
        .args(["attach", "-t", session_name])
        .status()
        .map_err(|e| {
            AppError::Tmux(format!("failed to attach to session '{session_name}': {e}"))
        })?;

    Ok(EnsureResult::Wrapped {
        exit_code: status.code().unwrap_or(0),
    })
}

/// tmux format that is true for a client attached to the board's session.
fn board_session_condition(session_name: &str) -> String {
    format!("#{{==:#{{session_name}},{session_name}}}")
}

/// Detach every client from the wrapper session, which closes the bork window
/// and leaves bork running. Returns false when bork isn't running in the
/// wrapper session (started inside the user's own tmux), so nothing detached.
pub fn detach_board_window() -> bool {
    if current_session_name().as_deref() != Some(BORK_TUI_SESSION) {
        return false;
    }
    tmux()
        .args(["detach-client", "-s", BORK_TUI_SESSION])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Name of the tmux session this process runs in.
fn current_session_name() -> Option<String> {
    let pane = std::env::var("TMUX_PANE").ok()?;
    let output = tmux()
        .args(["display-message", "-p", "-t", &pane, "#{session_name}"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

pub fn session_exists(name: &str) -> bool {
    tmux()
        .args(["has-session", "-t", name])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Check whether the first pane's process is still alive.
/// After a crash or battery death, the tmux session may survive but the
/// process inside it (bork) is dead. tmux marks this with `pane_dead`.
pub fn is_pane_alive(session: &str) -> bool {
    let target = format!("{session}:0.0");
    let output = tmux()
        .args(["display-message", "-t", &target, "-p", "#{pane_dead}"])
        .output();

    match output {
        Ok(o) if o.status.success() => {
            let val = String::from_utf8_lossy(&o.stdout).trim().to_string();
            // pane_dead is "1" when the process has exited, "0" when alive
            val != "1"
        }
        _ => false,
    }
}

/// List all tmux session names. Used by the background status worker.
pub fn list_sessions() -> HashSet<String> {
    let output = tmux()
        .args(["list-sessions", "-F", "#{session_name}"])
        .output();

    match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|s| s.to_string())
            .collect(),
        _ => HashSet::new(),
    }
}

pub fn create_session(name: &str, cwd: &Path) -> Result<(), AppError> {
    create_session_with_env(name, cwd, &[])
}

/// Like `create_session`, but the session's shells start with `env` set, so a
/// command typed into the pane later (say `claude -r` after the agent exits)
/// inherits it too.
pub fn create_session_with_env(
    name: &str,
    cwd: &Path,
    env: &[(&str, &str)],
) -> Result<(), AppError> {
    let mut command = tmux();
    command.args([
        "new-session",
        "-d",
        "-s",
        name,
        "-c",
        cwd.to_str().unwrap_or("."),
    ]);
    for (key, value) in env {
        command.arg("-e").arg(format!("{key}={value}"));
    }
    let status = command
        .stderr(Stdio::null())
        .status()
        .map_err(|e| AppError::Tmux(format!("failed to create session '{name}': {e}")))?;

    if !status.success() {
        return Err(AppError::Tmux(format!(
            "tmux new-session failed for '{name}'"
        )));
    }

    // Show a minimal status bar with detach hint
    set_option(name, "status", "on");
    set_option(name, "status-style", "bg=default,fg=colour8");
    set_option(name, "status-left", "");
    set_option(name, "status-right", " Ctrl+q: back to board ");
    set_option(name, "status-right-style", "bg=default,fg=colour8");
    set_option(name, "status-justify", "right");
    configure_extended_keys(name);

    Ok(())
}

/// Best-effort `tmux set-option`; failures are ignored (styling/key options are
/// non-critical and unsupported values are silently ignored on older tmux).
fn set_option(session_name: &str, option: &str, value: &str) {
    let _ = tmux()
        .args(["set-option", "-t", session_name, option, value])
        .stderr(Stdio::null())
        .status();
}

fn configure_extended_keys(session_name: &str) {
    // Forward modifier-bearing keys (Shift+Enter, Ctrl+Enter, etc.) through to bork.
    // Crossterm expects CSI-u; tmux's default xterm format emits CSI 27;...~
    // sequences for Shift+Enter, which crossterm 0.29 does not parse.
    set_option(session_name, "extended-keys", "always");
    set_option(session_name, "extended-keys-format", "csi-u");
}

/// Kill a tmux session. Returns whether a live session was killed; a missing
/// session (or missing tmux entirely) is `Ok(false)`.
///
/// Issue sessions should go through `agent::terminate_session` instead,
/// which also sweeps processes the agent leaked — calling this directly for
/// an issue session reintroduces orphan leaks.
pub fn kill_session(name: &str) -> Result<bool, AppError> {
    let output = match tmux().args(["kill-session", "-t", name]).output() {
        Ok(output) => output,
        // No tmux binary means no session to kill; same outcome as a missing
        // session, and CLI subcommands must keep working without tmux.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(AppError::Tmux(format!(
                "failed to kill session '{name}': {e}"
            )))
        }
    };

    if output.status.success() {
        return Ok(true);
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    if is_missing_session_error(&stderr) {
        return Ok(false);
    }

    Err(AppError::Tmux(format!(
        "tmux kill-session failed for '{name}': {}",
        stderr.trim()
    )))
}

/// Return the shell PID for every pane in a session. Missing sessions are an
/// empty set so termination remains idempotent.
#[cfg_attr(test, allow(dead_code))]
pub fn pane_pids(name: &str) -> Result<Vec<i32>, AppError> {
    let output = match tmux()
        .args(["list-panes", "-s", "-t", name, "-F", "#{pane_pid}"])
        .output()
    {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(AppError::Tmux(format!(
                "failed to list panes for session '{name}': {e}"
            )))
        }
    };

    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    if is_missing_session_error(&stderr) {
        return Ok(Vec::new());
    }

    Err(AppError::Tmux(format!(
        "tmux list-panes failed for '{name}': {}",
        stderr.trim()
    )))
}

/// Whether tmux's stderr means "the target does not exist", which callers
/// treat as "nothing to do" rather than a failure.
///
/// tmux words this per command, not per target: `kill-session` says "can't
/// find session" while `list-panes -s -t <session>` resolves the target
/// through its window layer and says "can't find window" (tmux 3.7c). Missing
/// the latter makes a dead session look like a hard error, which is enough to
/// wedge a card that can then never be deleted.
fn is_missing_session_error(stderr: &str) -> bool {
    stderr.contains("can't find session")
        || stderr.contains("can't find window")
        || stderr.contains("session not found")
        || stderr.contains("no server running")
}

pub fn send_keys(session: &str, keys: &str) -> Result<(), AppError> {
    let status = tmux()
        .args(["send-keys", "-t", session, keys, "Enter"])
        .stderr(Stdio::null())
        .status()
        .map_err(|e| AppError::Tmux(format!("failed to send keys to '{session}': {e}")))?;

    if !status.success() {
        return Err(AppError::Tmux(format!(
            "tmux send-keys failed for '{session}'"
        )));
    }
    Ok(())
}

pub fn create_command_window(
    session: &str,
    name: &str,
    cwd: &Path,
    command: &str,
) -> Result<(), AppError> {
    let status = tmux()
        .args([
            "new-window",
            "-t",
            session,
            "-n",
            name,
            "-c",
            cwd.to_str().unwrap_or("."),
            command,
        ])
        .stderr(Stdio::null())
        .status()
        .map_err(|error| AppError::Tmux(format!("failed to start '{name}': {error}")))?;
    if !status.success() {
        return Err(AppError::Tmux(format!(
            "tmux new-window failed for '{session}:{name}'"
        )));
    }
    Ok(())
}

pub fn create_window(session: &str, window_name: &str, cwd: &Path) -> Result<(), AppError> {
    let status = tmux()
        .args([
            "new-window",
            "-d",
            "-t",
            session,
            "-n",
            window_name,
            "-c",
            cwd.to_str().unwrap_or("."),
        ])
        .stderr(Stdio::null())
        .status()
        .map_err(|e| {
            AppError::Tmux(format!(
                "failed to create window '{window_name}' in '{session}': {e}"
            ))
        })?;

    if !status.success() {
        return Err(AppError::Tmux(format!(
            "tmux new-window failed for '{session}:{window_name}'"
        )));
    }

    Ok(())
}

/// Ids (`@3`) of `session`'s windows named `name`, in index order. Targeting
/// by id keeps working when two windows share the name.
pub fn window_ids(session: &str, name: &str) -> Result<Vec<String>, AppError> {
    let output = tmux()
        .args([
            "list-windows",
            "-t",
            session,
            "-F",
            "#{window_id} #{window_name}",
        ])
        .output()
        .map_err(|e| AppError::Tmux(format!("failed to list windows of '{session}': {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::Tmux(format!(
            "tmux list-windows failed for '{session}': {}",
            stderr.trim()
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, window_name)| *window_name == name)
        .map(|(id, _)| id.to_string())
        .collect())
}

/// A window's user option (`@name`), or `None` when unset.
pub fn window_option(target: &str, option: &str) -> Option<String> {
    let output = tmux()
        .args(["show-options", "-w", "-q", "-v", "-t", target, option])
        .output()
        .ok()?;

    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || value.is_empty() {
        return None;
    }
    Some(value)
}

pub fn set_window_option(target: &str, option: &str, value: &str) -> Result<(), AppError> {
    let status = tmux()
        .args(["set-option", "-w", "-t", target, option, value])
        .stderr(Stdio::null())
        .status()
        .map_err(|e| AppError::Tmux(format!("failed to set {option} on '{target}': {e}")))?;

    if !status.success() {
        return Err(AppError::Tmux(format!(
            "tmux set-option {option} failed for '{target}'"
        )));
    }
    Ok(())
}

/// Kill whatever runs in `target`'s pane and start a fresh shell in `cwd`.
pub fn respawn_pane(target: &str, cwd: &Path) -> Result<(), AppError> {
    let status = tmux()
        .args([
            "respawn-pane",
            "-k",
            "-t",
            target,
            "-c",
            cwd.to_str().unwrap_or("."),
        ])
        .stderr(Stdio::null())
        .status()
        .map_err(|e| AppError::Tmux(format!("failed to respawn '{target}': {e}")))?;

    if !status.success() {
        return Err(AppError::Tmux(format!(
            "tmux respawn-pane failed for '{target}'"
        )));
    }
    Ok(())
}

/// The foreground command of `target`'s active pane, e.g. `zsh` or `tuicr`.
pub fn pane_current_command(target: &str) -> Option<String> {
    let output = tmux()
        .args([
            "display-message",
            "-p",
            "-t",
            target,
            "#{pane_current_command}",
        ])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Rename `session`'s current window. An explicit name also switches off
/// tmux's `automatic-rename` for that window, so the name survives the
/// command inside it exiting.
pub fn rename_window(session: &str, window_name: &str) -> Result<(), AppError> {
    let status = tmux()
        .args(["rename-window", "-t", session, window_name])
        .stderr(Stdio::null())
        .status()
        .map_err(|e| {
            AppError::Tmux(format!(
                "failed to rename window to '{window_name}' in '{session}': {e}"
            ))
        })?;

    if !status.success() {
        return Err(AppError::Tmux(format!(
            "tmux rename-window failed for '{session}' -> '{window_name}'"
        )));
    }

    Ok(())
}

pub fn select_window(session: &str, window_name: &str) -> Result<(), AppError> {
    let status = tmux()
        .args(["select-window", "-t", &format!("{session}:{window_name}")])
        .stderr(Stdio::null())
        .status()
        .map_err(|e| {
            AppError::Tmux(format!(
                "failed to select window '{window_name}' in '{session}': {e}"
            ))
        })?;

    if !status.success() {
        return Err(AppError::Tmux(format!(
            "tmux select-window failed for '{session}:{window_name}'"
        )));
    }

    Ok(())
}

/// Open a session as a tmux popup overlay (95% of the screen).
/// This blocks until the user detaches or the popup closes.
pub fn open_popup(session: &str, title: &str) -> Result<(), AppError> {
    if !is_inside_tmux() {
        // Fallback: just attach directly
        let _ = tmux()
            .args(["attach", "-t", session])
            .stderr(Stdio::null())
            .status();
        return Ok(());
    }

    let attach_cmd = format!("tmux attach -t {}", shell_escape(session));
    let popup_title = format!(" {} ", title);

    let status = tmux()
        .args([
            "display-popup",
            "-E",
            "-w",
            "95%",
            "-h",
            "95%",
            "-T",
            &popup_title,
            &attach_cmd,
        ])
        .stderr(Stdio::null())
        .status()
        .map_err(|e| AppError::Tmux(format!("failed to open popup for '{session}': {e}")))?;

    if !status.success() {
        return Err(AppError::Tmux(format!(
            "tmux display-popup failed for '{session}'"
        )));
    }

    Ok(())
}

fn shell_escape(s: &str) -> String {
    // Simple escaping: wrap in single quotes, escape any internal single quotes
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(not(test))]
fn tmux() -> Command {
    Command::new("tmux")
}

// Tests run against a private tmux server so they never touch the
// developer's real sessions. An explicit -L also overrides $TMUX.
#[cfg(test)]
fn tmux() -> Command {
    let mut command = Command::new("tmux");
    command.args(["-L", "bork-test", "-f", "/dev/null"]);
    command
}

#[cfg(test)]
pub(super) fn tmux_available() -> bool {
    tmux().arg("-V").output().is_ok_and(|o| o.status.success())
}

#[cfg(test)]
pub(super) fn active_window_name(session: &str) -> Option<String> {
    let output = tmux()
        .args(["display-message", "-p", "-t", session, "#{window_name}"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
pub(super) fn set_session_option(session: &str, option: &str, value: &str) {
    let _ = tmux()
        .args(["set-option", "-t", session, option, value])
        .status();
}

#[cfg(test)]
pub(super) fn window_names(session: &str) -> Vec<String> {
    let output = tmux()
        .args(["list-windows", "-t", session, "-F", "#{window_name}"])
        .output();

    match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// The last `lines` lines of `target`'s pane, scrollback included, with
/// wrapped lines joined and the blank rows below the cursor dropped. Empty
/// when the pane can't be read.
pub fn capture_pane_history(target: &str, lines: usize) -> String {
    let start = format!("-{lines}");
    let output = tmux()
        .args(["capture-pane", "-p", "-J", "-S", &start, "-t", target])
        .output();
    match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim_end().to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
pub(super) fn capture_pane(target: &str) -> String {
    tmux()
        .args(["capture-pane", "-p", "-t", target])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_session_errors_are_harmless() {
        // Every wording tmux uses for a target that does not exist. The
        // window variant comes from `list-panes -s -t <session>`, verified
        // against tmux 3.7c; treating it as a real error wedges a card so it
        // can never be deleted.
        for stderr in [
            "can't find session: bork-1",
            "can't find window: bork-1",
            "session not found: bork-1",
            "no server running on /tmp/tmux",
        ] {
            assert!(
                is_missing_session_error(stderr),
                "should be harmless: {stderr}"
            );
        }
    }

    #[test]
    fn commands_typed_into_the_pane_later_see_the_session_env() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = format!("bork-env-{}", std::process::id());
        let cwd = std::env::temp_dir();
        create_session_with_env(&session, &cwd, &[("BORK_SESSION", "bork-bork-7")]).unwrap();
        send_keys(&session, "sh -c 'echo seen-$BORK_SESSION'").unwrap();
        let mut history = String::new();
        for _ in 0..50 {
            history = capture_pane_history(&session, 50);
            if history.lines().any(|line| line.starts_with("seen-")) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = kill_session(&session);

        assert!(
            history.lines().any(|line| line == "seen-bork-bork-7"),
            "{history}"
        );
    }

    #[test]
    fn pane_history_includes_scrollback_and_drops_trailing_blank_rows() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = format!("bork-history-{}", std::process::id());
        let cwd = std::env::temp_dir();
        create_session(&session, &cwd).unwrap();
        // More lines than the pane is tall, so the first ones are in scrollback.
        send_keys(
            &session,
            "for i in $(seq 1 120); do echo line-$i; done; echo all-done",
        )
        .unwrap();
        let mut history = String::new();
        for _ in 0..50 {
            history = capture_pane_history(&session, 200);
            if history.lines().any(|line| line == "all-done") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = kill_session(&session);

        assert!(history.lines().any(|line| line == "line-1"), "{history}");
        assert!(history.lines().any(|line| line == "line-120"), "{history}");
        assert!(!history.ends_with('\n'), "{history:?}");
    }

    #[test]
    fn pane_history_of_a_missing_session_is_empty() {
        assert_eq!(capture_pane_history("bork-no-such-session", 200), "");
    }

    #[test]
    fn connection_errors_are_not_treated_as_missing_sessions() {
        assert!(!is_missing_session_error(
            "error connecting to /tmp/tmux/default (Operation not permitted)"
        ));
    }
}
