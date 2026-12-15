//! The terminal multiplexer that hosts agent sessions. Callers use these
//! functions instead of a specific backend: tmux (the default) or Rex.
//!
//! tmux-only behaviour, like the `bork-tui` wrapper session and popups, stays
//! in `tmux` and isn't exposed here.

use std::collections::HashSet;
use std::path::Path;

use crate::error::AppError;
use crate::external::{rex, tmux};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Tmux,
    Rex,
}

static BACKEND: std::sync::OnceLock<Backend> = std::sync::OnceLock::new();

pub fn init(is_cli: bool) {
    BACKEND.get_or_init(|| {
        let board_dir = is_cli.then(crate::global_config::global_config_dir);
        choose_backend(
            crate::config::multiplexer_setting().as_deref(),
            std::env::var_os("TMUX").is_some(),
            rex::current_block().is_some(),
            board_dir.as_deref(),
        )
    });
}

#[cfg(not(test))]
pub fn backend() -> Backend {
    *BACKEND.get().expect("multiplexer initialized in main")
}

/// Tests always use tmux, against its private test server.
#[cfg(test)]
pub fn backend() -> Backend {
    Backend::Tmux
}

fn choose_backend(
    setting: Option<&str>,
    in_tmux: bool,
    in_rex: bool,
    board_dir: Option<&Path>,
) -> Backend {
    match setting {
        Some("rex") => Backend::Rex,
        Some("auto") if !in_tmux && (in_rex || board_dir.is_some_and(rex::board_running)) => {
            Backend::Rex
        }
        _ => Backend::Tmux,
    }
}

/// Wake the session poller whenever Rex reports a session change. No-op
/// under tmux, which has no event stream. Status refreshes pause while
/// `suspended` is set, like the other pollers.
pub fn watch_sessions(
    wake: std::sync::mpsc::Sender<()>,
    suspended: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    if backend() == Backend::Rex {
        rex::watch_sessions(wake, suspended);
    }
}

/// Lay Rex's program status records over agent statuses read from the hook
/// files. No-op under tmux, which has none.
pub fn overlay_native_statuses(
    statuses: &mut std::collections::HashMap<String, crate::types::AgentStatusInfo>,
) {
    if backend() == Backend::Rex {
        rex::overlay_native_statuses(statuses);
    }
}

/// How long the session poller sleeps between polls: Rex's event stream
/// wakes it on changes, so it only needs a slow safety net.
pub fn session_poll_interval() -> std::time::Duration {
    match backend() {
        Backend::Rex => std::time::Duration::from_secs(30),
        Backend::Tmux => std::time::Duration::from_secs(2),
    }
}

pub fn session_exists(name: &str) -> bool {
    match backend() {
        Backend::Tmux => tmux::session_exists(name),
        Backend::Rex => rex::session_exists(name),
    }
}

pub fn is_pane_alive(session: &str) -> bool {
    match backend() {
        Backend::Tmux => tmux::is_pane_alive(session),
        Backend::Rex => rex::is_pane_alive(session),
    }
}

pub fn list_sessions() -> HashSet<String> {
    match backend() {
        Backend::Tmux => tmux::list_sessions(),
        Backend::Rex => rex::list_sessions(),
    }
}

pub fn create_session(name: &str, cwd: &Path) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::create_session(name, cwd),
        Backend::Rex => rex::create_session_with_env(name, cwd, &[]),
    }
}

/// Create a session whose first window is named `window`. Rex names it as
/// it creates the session, so a sync pass can't rename it first.
pub fn create_named_session(name: &str, cwd: &Path, window: &str) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => {
            tmux::create_session(name, cwd)?;
            tmux::rename_window(name, window)
        }
        Backend::Rex => rex::create_named_session(name, cwd, window),
    }
}

pub fn create_session_with_env(
    name: &str,
    cwd: &Path,
    env: &[(&str, &str)],
) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::create_session_with_env(name, cwd, env),
        Backend::Rex => rex::create_session_with_env(name, cwd, env),
    }
}

// Only called outside tests: the agent module stubs these under test.
#[cfg_attr(test, allow(dead_code))]
pub fn kill_session(name: &str) -> Result<bool, AppError> {
    match backend() {
        Backend::Tmux => tmux::kill_session(name),
        Backend::Rex => rex::kill_session(name),
    }
}

// Only called outside tests: the agent module stubs these under test.
#[cfg_attr(test, allow(dead_code))]
pub fn pane_pids(name: &str) -> Result<Vec<i32>, AppError> {
    match backend() {
        Backend::Tmux => tmux::pane_pids(name),
        Backend::Rex => rex::pane_pids(name),
    }
}

pub fn send_keys(session: &str, keys: &str) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::send_keys(session, keys),
        Backend::Rex => rex::send_keys(session, keys),
    }
}

pub fn pane_current_command(target: &str) -> Option<String> {
    match backend() {
        Backend::Tmux => tmux::pane_current_command(target),
        Backend::Rex => rex::pane_current_command(target),
    }
}

/// The last `lines` lines of the pane. Pass a positive count: Rex has no
/// "visible screen" meaning for 0 the way tmux does.
pub fn capture_pane_history(target: &str, lines: usize) -> String {
    match backend() {
        Backend::Tmux => tmux::capture_pane_history(target, lines),
        Backend::Rex => rex::capture_pane_history(target, lines),
    }
}

pub fn create_window(session: &str, window_name: &str, cwd: &Path) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::create_window(session, window_name, cwd),
        Backend::Rex => rex::create_window(session, window_name, cwd),
    }
}

pub fn create_command_window(
    session: &str,
    name: &str,
    cwd: &Path,
    command: &str,
) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::create_command_window(session, name, cwd, command),
        Backend::Rex => rex::create_command_window(session, name, cwd, command),
    }
}

pub fn window_ids(session: &str, name: &str) -> Result<Vec<String>, AppError> {
    match backend() {
        Backend::Tmux => tmux::window_ids(session, name),
        Backend::Rex => rex::window_ids(session, name),
    }
}

pub fn select_window(session: &str, window_name: &str) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::select_window(session, window_name),
        Backend::Rex => rex::select_window(session, window_name),
    }
}

pub fn window_option(target: &str, option: &str) -> Option<String> {
    match backend() {
        Backend::Tmux => tmux::window_option(target, option),
        Backend::Rex => rex::window_option(target, option),
    }
}

pub fn set_window_option(target: &str, option: &str, value: &str) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::set_window_option(target, option, value),
        Backend::Rex => rex::set_window_option(target, option, value),
    }
}

pub fn respawn_pane(target: &str, cwd: &Path) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::respawn_pane(target, cwd),
        Backend::Rex => rex::respawn_pane(target, cwd),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_background_auto_commands_follow_a_live_rex_board() {
        let config = tempfile::tempdir().unwrap();
        let _board = rex::acquire_board_marker(config.path()).unwrap();
        let cli = |setting, in_tmux| choose_backend(setting, in_tmux, false, Some(config.path()));

        assert_eq!(cli(Some("auto"), false), Backend::Rex);
        assert_eq!(cli(Some("auto"), true), Backend::Tmux);
        assert_eq!(cli(Some("tmux"), false), Backend::Tmux);
        assert_eq!(cli(None, false), Backend::Tmux);
    }

    #[test]
    fn a_crashed_rex_board_cannot_redirect_a_later_tmux_board() {
        let config = tempfile::tempdir().unwrap();
        let background = || choose_backend(Some("auto"), false, false, Some(config.path()));
        assert_eq!(background(), Backend::Tmux);

        let board = rex::acquire_board_marker(config.path()).unwrap();
        std::fs::write(config.path().join(rex::BOARD_SESSION_FILE), "session:board").unwrap();
        assert_eq!(background(), Backend::Rex);
        drop(board);
        assert_eq!(background(), Backend::Tmux);

        let _tmux = crate::config::lock_exclusive(&config.path().join("bork.pid")).unwrap();
        assert_eq!(background(), Backend::Tmux);
    }

    #[test]
    fn tmux_is_the_default() {
        for setting in [None, Some("tmux"), Some("bogus")] {
            assert_eq!(choose_backend(setting, false, true, None), Backend::Tmux);
        }
    }

    #[test]
    fn auto_uses_terminal_context_for_tui_startup() {
        let tui = |in_tmux, in_rex| choose_backend(Some("auto"), in_tmux, in_rex, None);
        assert_eq!(tui(false, true), Backend::Rex);
        assert_eq!(tui(true, true), Backend::Tmux);
        assert_eq!(tui(false, false), Backend::Tmux);
    }

    #[test]
    fn rex_setting_always_picks_rex() {
        assert_eq!(choose_backend(Some("rex"), true, false, None), Backend::Rex);
    }
}
