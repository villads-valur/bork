//! The terminal multiplexer that hosts agent sessions. Callers use these
//! functions instead of a specific backend: tmux (the default) or Rex.
//!
//! tmux-only behaviour, like the `bork-tui` wrapper session and popups, stays
//! in `tmux` and isn't exposed here.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::error::AppError;
use crate::external::{rex, tmux};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Tmux,
    Rex,
}

/// The backend this process uses, picked once from the global config's
/// `multiplexer` setting and the terminal bork runs in.
#[cfg(not(test))]
pub fn backend() -> Backend {
    static BACKEND: std::sync::OnceLock<Backend> = std::sync::OnceLock::new();
    *BACKEND.get_or_init(|| {
        choose_backend(
            crate::config::multiplexer_setting().as_deref(),
            std::env::var_os("TMUX").is_some(),
            rex::current_block().is_some(),
        )
    })
}

/// Tests always use tmux, against its private test server.
#[cfg(test)]
pub fn backend() -> Backend {
    Backend::Tmux
}

/// `"rex"` always uses Rex. `"auto"` uses Rex inside a Rex terminal that
/// isn't itself running tmux. Anything else, or no setting, uses tmux.
fn choose_backend(setting: Option<&str>, in_tmux: bool, in_rex: bool) -> Backend {
    match setting {
        Some("rex") => Backend::Rex,
        Some("auto") if in_rex && !in_tmux => Backend::Rex,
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

/// One poll of the live sessions.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionPoll {
    pub names: HashSet<String>,
    /// When you last looked at each session, in seconds since the epoch.
    /// Empty under Rex, which doesn't report it, so nothing there ever
    /// counts as unread.
    pub seen: HashMap<String, u64>,
    /// When each session was created. Empty under Rex.
    pub created: HashMap<String, u64>,
    /// Sessions whose agent has exited, leaving the pane at its shell.
    /// Empty under Rex.
    pub exited: HashSet<String>,
    /// When the poll ran, in seconds since the epoch.
    pub at: u64,
}

/// How long a new session may sit at its shell before its agent counts as
/// exited: the launch command is typed in after the session exists.
const LAUNCH_GRACE_SECS: u64 = 15;

pub fn poll_sessions() -> SessionPoll {
    let at = crate::clock::unix_now();
    match backend() {
        Backend::Tmux => {
            let times = tmux::list_session_times(at);
            let exited = tmux::sessions_at_a_shell()
                .into_iter()
                .filter(|name| {
                    times
                        .get(name)
                        .is_some_and(|times| times.created + LAUNCH_GRACE_SECS <= at)
                })
                .collect();
            SessionPoll {
                names: times.keys().cloned().collect(),
                seen: times.iter().map(|(n, t)| (n.clone(), t.seen)).collect(),
                created: times.iter().map(|(n, t)| (n.clone(), t.created)).collect(),
                exited,
                at,
            }
        }
        Backend::Rex => SessionPoll {
            names: rex::list_sessions(),
            at,
            ..Default::default()
        },
    }
}

pub fn create_session(name: &str, cwd: &Path) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::create_session(name, cwd),
        Backend::Rex => rex::create_session_with_env(name, cwd, &[], None),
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

/// Create a session with `env` set in its shells and its first window
/// named `window` from the start.
pub fn create_session_with_env(
    name: &str,
    cwd: &Path,
    env: &[(&str, &str)],
    window: &str,
) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::create_session_with_env(name, cwd, env, Some(window)),
        Backend::Rex => rex::create_session_with_env(name, cwd, env, Some(window)),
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

/// Put `text` in the message box of a session's agent, without sending it.
/// It goes to the pane the agent was started in, whichever window is open.
pub fn paste_to_agent(session: &str, text: &str) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::paste_to_agent(session, text),
        Backend::Rex => rex::type_to_agent(session, text),
    }
}

pub fn press_enter(session: &str) -> Result<(), AppError> {
    match backend() {
        Backend::Tmux => tmux::press_enter(session),
        Backend::Rex => rex::press_enter(session),
    }
}

/// Whether the agent's pane is at a shell right now. Unlike
/// `SessionPoll::exited` this has no launch grace, and it works under Rex.
pub fn agent_pane_at_a_shell(session: &str) -> bool {
    match backend() {
        Backend::Tmux => tmux::sessions_at_a_shell().contains(session),
        Backend::Rex => rex::pane_current_command(session)
            .is_some_and(|command| crate::external::process::is_shell(&command)),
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
    fn tmux_is_the_default() {
        assert_eq!(choose_backend(None, false, true), Backend::Tmux);
        assert_eq!(choose_backend(Some("tmux"), false, true), Backend::Tmux);
        assert_eq!(choose_backend(Some("bogus"), false, true), Backend::Tmux);
    }

    #[test]
    fn auto_picks_rex_only_in_rex_outside_tmux() {
        assert_eq!(choose_backend(Some("auto"), false, true), Backend::Rex);
        assert_eq!(choose_backend(Some("auto"), true, true), Backend::Tmux);
        assert_eq!(choose_backend(Some("auto"), false, false), Backend::Tmux);
    }

    #[test]
    fn rex_setting_always_picks_rex() {
        assert_eq!(choose_backend(Some("rex"), true, false), Backend::Rex);
    }
}
