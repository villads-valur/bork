//! The terminal multiplexer that hosts agent sessions. Callers use these
//! functions instead of a specific backend: tmux (the default) or Rex.
//!
//! tmux-only behaviour, like the `bork-tui` wrapper session, popups and
//! tuicr review windows, stays in `tmux` and isn't exposed here.

use std::collections::HashSet;
use std::path::Path;

use crate::error::AppError;
use crate::external::{rex, tmux};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Tmux,
    Rex,
}

/// The backend this process uses, picked once from the global config's
/// `multiplexer` setting: `"rex"` uses Rex, anything else tmux.
#[cfg(not(test))]
pub fn backend() -> Backend {
    static BACKEND: std::sync::OnceLock<Backend> = std::sync::OnceLock::new();
    *BACKEND.get_or_init(|| match crate::config::multiplexer_setting().as_deref() {
        Some("rex") => Backend::Rex,
        _ => Backend::Tmux,
    })
}

/// Tests always use tmux, against its private test server.
#[cfg(test)]
pub fn backend() -> Backend {
    Backend::Tmux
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

pub fn capture_pane_history(target: &str, lines: usize) -> String {
    match backend() {
        Backend::Tmux => tmux::capture_pane_history(target, lines),
        Backend::Rex => rex::capture_pane_history(target, lines),
    }
}
