//! Rex backend for `external::mux`: agent sessions are Rex sessions, driven
//! through the `rex` CLI.
//!
//! Targets use the same shape as tmux's: `session` or `session:window`, where
//! `session` is a Rex session label and `window` is a window label or a Rex
//! window ID. A target without a window means the session's first window, and
//! a pane target means that window's first block.
//!
//! Differences from tmux that callers don't see:
//! - A Rex session outlives its last window, so a session with no windows
//!   counts as gone, and creating a session reaps empty ones with its label.
//! - Rex has no window options, so `set_window_option` keeps values in files
//!   under the temp dir, keyed by window ID.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;

use crate::error::AppError;
use crate::external::curl::base64;
use crate::external::run::{self, RunError};
use crate::external::{ports, process};
use crate::types::{AgentStatus, AgentStatusInfo};

/// Rex sets this in every terminal it opens. It names the block (pane).
const REX_BLOCK_ENV: &str = "REX_BLOCK";

/// The Rex block bork runs in, or `None` outside Rex. Inside tmux the
/// variable is only inherited from the Rex terminal tmux runs in, so it
/// doesn't count.
pub fn current_block() -> Option<String> {
    if std::env::var_os("TMUX").is_some() {
        return None;
    }
    std::env::var(REX_BLOCK_ENV)
        .ok()
        .filter(|block| !block.is_empty())
}

// ---------------------------------------------------------------------------
// Snapshot of every session, window and block, from one `rex do` call.

/// Lists every session with its windows and their blocks. `session.view`
/// needs an attached stream, so the script attaches to each session briefly.
const SNAPSHOT_SCRIPT: &str = r#"
local out = {}
for _, s in ipairs(rex.call("session.list").sessions or {}) do
  rex.call("session.attach", { session_id = s.session_id })
  local view = rex.call("session.view", { session_id = s.session_id })
  rex.call("session.detach", { session_id = s.session_id })
  local windows = {}
  -- nil when the session ended after session.list.
  for _, w in ipairs(view and view.windows or {}) do
    local blocks = {}
    for _, layer in ipairs(w.layers or {}) do
      for _, b in ipairs(layer.blocks or {}) do
        table.insert(blocks, b.block_id)
      end
    end
    table.insert(windows, { window_id = w.window_id, label = w.label or "", blocks = blocks })
  end
  table.insert(out, {
    session_id = s.session_id,
    label = s.label,
    active_window_id = view and view.active_window_id,
    windows = windows,
  })
end
return { sessions = out }
"#;

#[derive(Debug, Default, Deserialize)]
struct Snapshot {
    #[serde(default, deserialize_with = "list_or_empty_object")]
    sessions: Vec<Session>,
}

#[derive(Debug, Deserialize)]
struct Session {
    session_id: String,
    label: String,
    /// The tab the session shows, e.g. the tuicr tab a review just focused.
    #[serde(default)]
    active_window_id: Option<String>,
    // Lua encodes an empty table as `{}`, not `[]`.
    #[serde(default, deserialize_with = "list_or_empty_object")]
    windows: Vec<Window>,
}

#[derive(Debug, Deserialize)]
struct Window {
    window_id: String,
    #[serde(default)]
    label: String,
    #[serde(default, deserialize_with = "list_or_empty_object")]
    blocks: Vec<String>,
}

fn list_or_empty_object<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.as_object().is_some_and(|map| map.is_empty()) {
        return Ok(Vec::new());
    }
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

const SNAPSHOT_ARGS: [&str; 4] = ["do", "--json", "-e", SNAPSHOT_SCRIPT];

impl Snapshot {
    fn load() -> Result<Snapshot, AppError> {
        parse_snapshot(&rex(&SNAPSHOT_ARGS)?)
    }

    /// The live session with this label. Empty sessions don't count.
    fn live(&self, label: &str) -> Option<&Session> {
        self.sessions
            .iter()
            .find(|session| session.label == label && !session.windows.is_empty())
    }

    /// The session bork's own terminal is in, when bork runs in Rex.
    fn board(&self) -> Option<&Session> {
        self.session_of_block(&current_block()?)
    }

    fn session_of_block(&self, block: &str) -> Option<&Session> {
        self.sessions.iter().find(|session| {
            session
                .windows
                .iter()
                .any(|window| window.blocks.iter().any(|b| b == block))
        })
    }
}

fn parse_snapshot(output: &str) -> Result<Snapshot, AppError> {
    serde_json::from_str(output)
        .map_err(|e| AppError::Rex(format!("unexpected rex snapshot output: {e}")))
}

impl Session {
    fn window(&self, window: Option<&str>) -> Option<&Window> {
        let Some(name) = window else {
            return self.windows.first();
        };
        self.windows
            .iter()
            .find(|w| w.window_id == name || w.label == name)
    }
}

/// Split a target into its session label and optional window. Rex window
/// IDs contain a colon themselves, so only the first one separates.
fn split_target(target: &str) -> (&str, Option<&str>) {
    match target.split_once(':') {
        Some((session, window)) if !window.is_empty() => (session, Some(window)),
        Some((session, _)) => (session, None),
        None => (target, None),
    }
}

/// The window a target names, with its session.
fn resolve_window<'a>(
    snapshot: &'a Snapshot,
    target: &str,
) -> Result<(&'a Session, &'a Window), AppError> {
    let (label, window) = split_target(target);
    let session = snapshot
        .live(label)
        .ok_or_else(|| AppError::Rex(format!("rex session '{label}' not found")))?;
    let window = session
        .window(window)
        .ok_or_else(|| AppError::Rex(format!("rex window '{target}' not found")))?;
    Ok((session, window))
}

/// A block with the session holding it. Block commands need both: without
/// `-s`, rex looks for the block in the caller's own session, which is the
/// board's when bork runs in Rex.
struct Pane {
    session_id: String,
    block: String,
}

impl Pane {
    /// `rex <command> -s <session> -b <block> <rest...>`.
    fn run(&self, command: &[&str], rest: &[&str]) -> Result<String, AppError> {
        let mut args: Vec<&str> = command.to_vec();
        args.extend(["-s", self.session_id.as_str(), "-b", self.block.as_str()]);
        args.extend(rest);
        rex(&args)
    }
}

/// The pane a target names: its window's first block.
fn resolve_pane(target: &str) -> Result<Pane, AppError> {
    pane_in(&Snapshot::load()?, target)
}

fn pane_in(snapshot: &Snapshot, target: &str) -> Result<Pane, AppError> {
    let (session, window) = resolve_window(snapshot, target)?;
    let block = window
        .blocks
        .first()
        .cloned()
        .ok_or_else(|| AppError::Rex(format!("rex window '{target}' has no pane")))?;
    Ok(Pane {
        session_id: session.session_id.clone(),
        block,
    })
}

// ---------------------------------------------------------------------------
// Block process info.

#[derive(Debug, Deserialize)]
struct ProcessInfo {
    child: Option<ProcessEntry>,
    foreground: Option<ProcessEntry>,
}

#[derive(Debug, Deserialize)]
struct ProcessEntry {
    pid: u32,
    name: String,
}

fn process_info(pane: &Pane) -> Option<ProcessInfo> {
    let output = pane.run(&["block", "call"], &["process"]).ok()?;
    serde_json::from_str(&output).ok()
}

// ---------------------------------------------------------------------------
// The `mux` API.

pub fn session_exists(name: &str) -> bool {
    Snapshot::load().is_ok_and(|snapshot| snapshot.live(name).is_some())
}

/// Whether the session's pane still runs a program. Only a missing session
/// or pane counts as dead: one failed `rex` call shouldn't abort a launch,
/// which has its own timeout.
pub fn is_pane_alive(session: &str) -> bool {
    let Ok(snapshot) = Snapshot::load() else {
        return true;
    };
    let Ok(pane) = pane_in(&snapshot, session) else {
        return false;
    };
    let Ok(output) = pane.run(&["block", "call"], &["process"]) else {
        return true;
    };
    serde_json::from_str::<ProcessInfo>(&output).map_or(true, |info| info.child.is_some())
}

pub fn list_sessions() -> HashSet<String> {
    Snapshot::load()
        .map(|snapshot| live_labels(&snapshot))
        .unwrap_or_default()
}

fn live_labels(snapshot: &Snapshot) -> HashSet<String> {
    snapshot
        .sessions
        .iter()
        .filter(|session| !session.windows.is_empty())
        .map(|session| session.label.clone())
        .collect()
}

pub fn create_session_with_env(
    name: &str,
    cwd: &Path,
    env: &[(&str, &str)],
) -> Result<(), AppError> {
    create_session_in(name, cwd, env, None)
}

/// Create a session whose first window is already named `window`, so
/// nothing can see it under another name in between.
pub fn create_named_session(name: &str, cwd: &Path, window: &str) -> Result<(), AppError> {
    create_session_in(name, cwd, &[], Some(window))
}

fn create_session_in(
    name: &str,
    cwd: &Path,
    env: &[(&str, &str)],
    window: Option<&str>,
) -> Result<(), AppError> {
    let snapshot = Snapshot::load()?;
    // tmux refuses a duplicate session name; Rex would happily make two.
    if snapshot.live(name).is_some() {
        return Err(AppError::Rex(format!(
            "rex session '{name}' already exists"
        )));
    }
    reap_empty_sessions(&snapshot, name)?;
    rex(&new_session_args(name, cwd, env, window))?;
    Ok(())
}

fn new_session_args(
    name: &str,
    cwd: &Path,
    env: &[(&str, &str)],
    window: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "new".to_string(),
        name.to_string(),
        "-c".to_string(),
        cwd.to_str().unwrap_or(".").to_string(),
    ];
    for (key, value) in env {
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    if let Some(window) = window {
        args.push("--window".to_string());
        args.push(window.to_string());
    }
    args
}

/// Kill sessions with this label that have no windows left, so a new
/// session doesn't share its label with a dead one.
fn reap_empty_sessions(snapshot: &Snapshot, name: &str) -> Result<(), AppError> {
    for session in &snapshot.sessions {
        if session.label == name && session.windows.is_empty() {
            rex(&["kill", session.session_id.as_str()])?;
        }
    }
    remove_stale_options(snapshot);
    Ok(())
}

/// Remove saved window options of windows that no longer exist (a closed
/// tuicr window, a session that ended), since window ids are never reused.
/// Dirs changed in the last minute stay: another bork may have just made
/// the window, after `snapshot` was taken. Best effort.
fn remove_stale_options(snapshot: &Snapshot) {
    const GRACE: std::time::Duration = std::time::Duration::from_secs(60);
    let Ok(entries) = fs::read_dir(state_dir()) else {
        return;
    };
    let live: HashSet<String> = snapshot
        .sessions
        .iter()
        .flat_map(|session| &session.windows)
        .map(|window| file_safe(&window.window_id))
        .collect();
    for entry in entries.flatten() {
        let recent = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < GRACE));
        if !recent && !live.contains(entry.file_name().to_string_lossy().as_ref()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// The snapshot, or `None` without Rex or its server: then there are no
/// sessions to act on, as with tmux when no server runs.
fn reachable_snapshot() -> Result<Option<Snapshot>, AppError> {
    match rex_stdout(&SNAPSHOT_ARGS) {
        Ok(output) => parse_snapshot(&output).map(Some),
        Err(error) if is_unreachable(&error) => Ok(None),
        Err(error) => Err(rex_error(&error, &SNAPSHOT_ARGS)),
    }
}

pub fn kill_session(name: &str) -> Result<bool, AppError> {
    let Some(snapshot) = reachable_snapshot()? else {
        return Ok(false);
    };
    let mut killed = false;
    for session in snapshot.sessions.iter().filter(|s| s.label == name) {
        rex(&["kill", session.session_id.as_str()])?;
        killed |= !session.windows.is_empty();
        for window in &session.windows {
            let _ = fs::remove_dir_all(option_dir(&window.window_id));
        }
    }
    Ok(killed)
}

pub fn pane_pids(name: &str) -> Result<Vec<i32>, AppError> {
    let Some(snapshot) = reachable_snapshot()? else {
        return Ok(Vec::new());
    };
    let Some(session) = snapshot.live(name) else {
        return Ok(Vec::new());
    };
    Ok(session
        .windows
        .iter()
        .flat_map(|window| window.blocks.iter())
        .map(|block| Pane {
            session_id: session.session_id.clone(),
            block: block.clone(),
        })
        .filter_map(|pane| process_info(&pane)?.child)
        .filter_map(|child| i32::try_from(child.pid).ok())
        .collect())
}

pub fn send_keys(target: &str, keys: &str) -> Result<(), AppError> {
    let pane = resolve_pane(target)?;
    pane.run(&["send"], &["--", keys])?;
    pane.run(&["send-key"], &["enter"])?;
    Ok(())
}

/// File in bork's global config dir holding the board's Rex session ID, for
/// the `bork_board` action in the user's Rex config to switch back to.
pub const BOARD_SESSION_FILE: &str = "rex-board-session";

pub fn record_board_session(config_dir: &Path) -> Option<fs::File> {
    let mut marker = acquire_board_marker(config_dir).ok()?;
    if let Ok(snapshot) = Snapshot::load() {
        if let Some(board) = snapshot.board() {
            let _ = marker.write_all(board.session_id.as_bytes());
        }
    }
    Some(marker)
}

pub(super) fn acquire_board_marker(config_dir: &Path) -> std::io::Result<fs::File> {
    let path = config_dir.join(BOARD_SESSION_FILE);
    let pending = path.with_extension("tmp");
    let marker = fs::File::create(&pending)?;
    marker.try_lock()?;
    fs::rename(pending, path)?;
    Ok(marker)
}

pub fn board_running(config_dir: &Path) -> bool {
    let Ok(marker) = fs::File::open(config_dir.join(BOARD_SESSION_FILE)) else {
        return false;
    };
    matches!(marker.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
}

/// Remove the saved board session on quit, so Ctrl+q reaches other
/// programs while no board runs.
pub fn forget_board_session(config_dir: &Path) {
    let _ = fs::remove_file(config_dir.join(BOARD_SESSION_FILE));
}

/// The pane's running program. Rex reports the foreground process group's
/// leader, which can be a shell wrapper around the real program, so look
/// through such shells to the program they run, as tmux reports it.
pub fn pane_current_command(target: &str) -> Option<String> {
    let pane = resolve_pane(target).ok()?;
    let info = process_info(&pane)?;
    let child = info.child.as_ref().map(|child| child.pid);
    let process = info.foreground.or(info.child)?;
    if !process::is_shell(&process.name) {
        return Some(process.name);
    }
    // The block's child is `login`. A shell started right under it is the
    // user's shell, idle at its prompt: its children are prompt helpers, not
    // the program it runs.
    let table = ports::build_process_table();
    let parent = table.get(&process.pid).map(|info| info.ppid);
    if parent.is_some() && parent == child {
        return Some(process.name);
    }
    Some(program_under_shells(process.pid, &process.name, &table))
}

/// Starting at shell `pid`, follow each shell's newest child until reaching
/// a program that isn't a shell. A shell with no children is the answer.
fn program_under_shells(pid: u32, name: &str, table: &HashMap<u32, ports::ProcessInfo>) -> String {
    let mut pid = pid;
    let mut name = name.to_string();
    while process::is_shell(&name) {
        let Some((child, info)) = table
            .iter()
            .filter(|(_, info)| info.ppid == pid)
            .max_by_key(|(child, _)| **child)
        else {
            break;
        };
        pid = *child;
        name = info
            .name
            .rsplit('/')
            .next()
            .unwrap_or(&info.name)
            .to_string();
    }
    name
}

pub fn capture_pane_history(target: &str, lines: usize) -> String {
    let Ok(pane) = resolve_pane(target) else {
        return String::new();
    };
    let Ok(output) = pane.run(&["capture"], &["--trim", "--unwrap"]) else {
        return String::new();
    };
    last_lines(&output, lines)
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join("\n")
}

pub fn create_window(session: &str, window_name: &str, cwd: &Path) -> Result<(), AppError> {
    rex(&new_window_args(
        session,
        window_name,
        cwd,
        &["--focus=false"],
    )?)?;
    Ok(())
}

pub fn create_command_window(
    session: &str,
    name: &str,
    cwd: &Path,
    command: &str,
) -> Result<(), AppError> {
    rex(&new_window_args(
        session,
        name,
        cwd,
        &["--", "sh", "-c", command],
    )?)?;
    Ok(())
}

/// `rex window new` in `session`.
fn new_window_args(
    session: &str,
    name: &str,
    cwd: &Path,
    rest: &[&str],
) -> Result<Vec<String>, AppError> {
    let snapshot = Snapshot::load()?;
    let session_id = &snapshot
        .live(session)
        .ok_or_else(|| AppError::Rex(format!("rex session '{session}' not found")))?
        .session_id;
    let mut args: Vec<String> = ["window", "new", "-s", session_id.as_str(), name, "-c"]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
    args.push(cwd.to_str().unwrap_or(".").to_string());
    args.extend(rest.iter().map(|arg| arg.to_string()));
    Ok(args)
}

pub fn window_ids(session: &str, name: &str) -> Result<Vec<String>, AppError> {
    let snapshot = Snapshot::load()?;
    let session = snapshot
        .live(session)
        .ok_or_else(|| AppError::Rex(format!("rex session '{session}' not found")))?;
    Ok(session
        .windows
        .iter()
        .filter(|window| window.label == name)
        .map(|window| window.window_id.clone())
        .collect())
}

/// Name each `(session, name)`'s first window, from one snapshot. A
/// session that is gone is skipped: there is nothing left to name. Returns
/// the failures.
pub fn rename_windows(names: &[(String, String)]) -> Result<Vec<AppError>, AppError> {
    let snapshot = Snapshot::load()?;
    Ok(names
        .iter()
        .filter_map(|(session, name)| rename_first_window(snapshot.live(session)?, name).err())
        .collect())
}

/// Name the session's first window `window_name`, unless it already has
/// that name or is a review session's tuicr window, which tuicr finds by
/// its name.
fn rename_first_window(session: &Session, window_name: &str) -> Result<(), AppError> {
    let Some(window) = session.windows.first() else {
        return Ok(());
    };
    if window.label == window_name || window.label == "tuicr" {
        return Ok(());
    }
    rex(&[
        "window",
        "rename",
        "-s",
        session.session_id.as_str(),
        window.window_id.as_str(),
        window_name,
    ])?;
    Ok(())
}

pub fn select_window(session: &str, window_name: &str) -> Result<(), AppError> {
    let snapshot = Snapshot::load()?;
    let (found, window) = resolve_window(&snapshot, &format!("{session}:{window_name}"))?;
    rex(&[
        "focus",
        "-s",
        found.session_id.as_str(),
        window.window_id.as_str(),
    ])?;
    Ok(())
}

pub fn window_option(target: &str, option: &str) -> Option<String> {
    let snapshot = Snapshot::load().ok()?;
    let (_, window) = resolve_window(&snapshot, target).ok()?;
    let value = fs::read_to_string(option_path(&window.window_id, option)).ok()?;
    let value = value.trim().to_string();
    (!value.is_empty()).then_some(value)
}

pub fn set_window_option(target: &str, option: &str, value: &str) -> Result<(), AppError> {
    let snapshot = Snapshot::load()?;
    let (_, window) = resolve_window(&snapshot, target)?;
    let path = option_path(&window.window_id, option);
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&path, value)
    };
    write().map_err(|e| AppError::Rex(format!("failed to save {option} for '{target}': {e}")))
}

/// Where the Rex backend keeps what Rex itself can't store.
fn state_dir() -> PathBuf {
    std::env::temp_dir().join("bork-rex-options")
}

fn option_dir(window_id: &str) -> PathBuf {
    state_dir().join(file_safe(window_id))
}

fn option_path(window_id: &str, option: &str) -> PathBuf {
    option_dir(window_id).join(file_safe(option))
}

fn file_safe(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Replace the target's pane with a fresh shell in `cwd`, as
/// `tmux respawn-pane -k`: open the new block beside the old one, then close
/// the old one so the window keeps a single pane.
pub fn respawn_pane(target: &str, cwd: &Path) -> Result<(), AppError> {
    let old = resolve_pane(target)?;
    let cwd = cwd.to_str().unwrap_or(".");
    old.run(&["split"], &["-c", cwd, "--focus=false"])?;
    rex(&[
        "block",
        "close",
        "-s",
        old.session_id.as_str(),
        old.block.as_str(),
    ])?;
    Ok(())
}

/// Show `session` in the Rex app that shows the board. The board keeps
/// running in its own session; the user comes back with the `bork_board`
/// action from their Rex config.
pub fn open_session(session: &str) -> Result<(), AppError> {
    let snapshot = Snapshot::load()?;
    let target = snapshot
        .live(session)
        .ok_or_else(|| AppError::Rex(format!("rex session '{session}' not found")))?;
    let board = snapshot.board().map(|board| board.session_id.clone());
    let client = board_client(board.as_deref())?;
    let mut args = vec![
        "-C".to_string(),
        client,
        "do".to_string(),
        "session.select".to_string(),
    ];
    args.extend(select_args(
        &target.session_id,
        target.active_window_id.as_deref(),
    ));
    rex(&args)?;
    Ok(())
}

/// `session.select` arguments that show `session` on its active tab. The
/// app otherwise returns to the tab it last showed there, so a tab bork just
/// focused (a review's tuicr) would stay hidden.
fn select_args(session_id: &str, active_window_id: Option<&str>) -> Vec<String> {
    let mut args = vec![format!("session_id={session_id}")];
    if let Some(window) = active_window_id {
        args.push(format!("window_id={window}"));
    }
    args
}

/// An `OSC 7501` program-status report marking record `id` blocked, which
/// Rex shows on the board's tab and session. Writing it to the board's own
/// terminal is enough; Rex drops blocked records when bork exits.
pub fn blocked_status(id: &str, title: &str, message: &str) -> String {
    format!(
        "\x1b]7501;state=blocked:app=bork:id={}:title={}:msg={}\x1b\\",
        status_id(id),
        base64(title.as_bytes()),
        base64(message.as_bytes())
    )
}

/// An `OSC 7501` report removing record `id`.
pub fn clear_status(id: &str) -> String {
    format!("\x1b]7501;state=clear:id={}\x1b\\", status_id(id))
}

/// Record ids allow only `[A-Za-z0-9_.,+/=-]`.
fn status_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_.,+/=-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// An agent session's place in the Rex sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarEntry {
    pub session: String,
    pub collapsed: bool,
}

/// Order the agent sessions in Rex's sidebar as `entries` lists them, right
/// after the board's session, and collapse or expand each one. Sessions that
/// aren't in `entries` keep their place.
pub fn arrange_sidebar(entries: &[SidebarEntry]) -> Result<(), AppError> {
    let snapshot = Snapshot::load()?;
    let board = snapshot.board().map(|board| board.session_id.clone());
    let wanted: Vec<(&str, bool)> = entries
        .iter()
        .filter_map(|entry| {
            let session = snapshot.live(&entry.session)?;
            Some((session.session_id.as_str(), entry.collapsed))
        })
        .collect();

    let mut moves = Vec::new();
    if let Some(board) = &board {
        let order: Vec<&str> = snapshot
            .sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect();
        let ids: Vec<&str> = wanted.iter().map(|(id, _)| *id).collect();
        moves = plan_moves(&order, board, &ids);
    }
    if moves.is_empty() && wanted.is_empty() {
        return Ok(());
    }

    let client = board_client(board.as_deref())?;
    let script = sidebar_script(&moves, &wanted);
    rex(&["-C", client.as_str(), "do", "-e", script.as_str()])?;
    Ok(())
}

/// One Lua script that applies every sidebar move and collapse, so a
/// reorder costs one `rex` process instead of one per session.
fn sidebar_script(moves: &[(&str, Option<&str>)], collapse: &[(&str, bool)]) -> String {
    let mut script = String::new();
    for (session, before) in moves {
        let before = before.map_or(String::new(), |b| {
            format!(", before_session_id = {}", lua_string(b))
        });
        script.push_str(&format!(
            "rex.call(\"session.move\", {{ session_id = {}{before} }})\n",
            lua_string(session)
        ));
    }
    for (session, collapsed) in collapse {
        let action = if *collapsed {
            "session.collapse"
        } else {
            "session.expand"
        };
        script.push_str(&format!(
            "rex.client.queue(\"{action}\", {{ session_id = {} }})\n",
            lua_string(session)
        ));
    }
    script
}

fn lua_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Moves that put `wanted` right after `board`, in order: each as
/// `(session, before)`, where `before` is the session to place it in front
/// of (`None` for the end). Empty when they're already there.
fn plan_moves<'a>(
    order: &[&'a str],
    board: &str,
    wanted: &[&'a str],
) -> Vec<(&'a str, Option<&'a str>)> {
    let Some(board_at) = order.iter().position(|id| *id == board) else {
        return Vec::new();
    };
    let after_board = &order[board_at + 1..];
    if after_board.starts_with(wanted) {
        return Vec::new();
    }
    let anchor = after_board.iter().find(|id| !wanted.contains(id)).copied();
    wanted.iter().map(|id| (*id, anchor)).collect()
}

/// What a `rex events --json` line is about.
#[derive(Debug, PartialEq, Eq)]
enum EventKind {
    /// Sessions, their labels or their windows changed.
    Structure,
    /// A program in some terminal reported or dropped a status.
    Status,
    Other,
}

fn classify_event(line: &str) -> EventKind {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return EventKind::Other;
    };
    match value["type"].as_str() {
        Some("session_created" | "session_destroyed" | "session_label_changed") => {
            EventKind::Structure
        }
        Some("session_event") => {
            let event = &value["payload"]["event"];
            match event["type"].as_str() {
                Some("session_label_changed" | "session_view_changed") => EventKind::Structure,
                Some("block_event")
                    if event["payload"]["name"]
                        .as_str()
                        .is_some_and(|name| name.starts_with("program_status")) =>
                {
                    EventKind::Status
                }
                _ => EventKind::Other,
            }
        }
        _ => EventKind::Other,
    }
}

/// Close every fd but stdio in `command`'s child before it execs. Another
/// thread can be starting a process at the same moment, and on macOS its
/// pipes are open without close-on-exec for a short while. A long-lived
/// child that inherits one keeps it open, and whoever reads that pipe never
/// sees EOF: `rex events` once held a snapshot's stdout this way, and the
/// session poller hung for good.
fn without_inherited_fds(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // Read the limit here: the child may only make async-signal-safe calls.
    let max_fd = match unsafe { libc::sysconf(libc::_SC_OPEN_MAX) } {
        n if n > 0 => n.min(65_536) as libc::c_int,
        _ => 1024,
    };
    // SAFETY: the hook only calls close(2), which is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            for fd in 3..max_fd {
                libc::close(fd);
            }
            Ok(())
        });
    }
}

/// Follow `rex events` and send `()` on `wake` whenever sessions or their
/// windows change, so the session poller refreshes at once. Program status
/// reports refresh the native agent statuses (see `overlay_native_statuses`).
/// Reconnects when the stream ends, and stops when `wake` is closed.
pub fn watch_sessions(
    wake: std::sync::mpsc::Sender<()>,
    suspended: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::io::{BufRead, BufReader};
    let (status_tx, status_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || native_status_loop(&status_rx, &suspended));
    std::thread::spawn(move || {
        let mut backoff = std::time::Duration::from_secs(1);
        loop {
            let mut command = rex_command();
            command
                .args(["events", "--all", "--json"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            without_inherited_fds(&mut command);
            let child = command.spawn();
            if let Ok(mut child) = child {
                *events_child().lock().unwrap_or_else(|e| e.into_inner()) = Some(child.id());
                if let Some(stdout) = child.stdout.take() {
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        backoff = std::time::Duration::from_secs(1);
                        let sent = match classify_event(&line) {
                            EventKind::Structure => wake.send(()).is_ok(),
                            EventKind::Status => status_tx.send(()).is_ok(),
                            EventKind::Other => true,
                        };
                        if !sent {
                            let _ = child.kill();
                            return;
                        }
                    }
                }
                let _ = child.wait();
                *events_child().lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            // The stream dropped: refresh once, then retry with backoff.
            if wake.send(()).is_err() || status_tx.send(()).is_err() {
                return;
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(std::time::Duration::from_secs(30));
        }
    });
}

/// The pid of the running `rex events` child, so bork can stop it on quit:
/// it would otherwise outlive bork until the next event fails to write.
fn events_child() -> &'static Mutex<Option<u32>> {
    static CHILD: OnceLock<Mutex<Option<u32>>> = OnceLock::new();
    CHILD.get_or_init(|| Mutex::new(None))
}

pub fn stop_watching_sessions() {
    if let Some(pid) = events_child()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        // SAFETY: kill(2) on a pid we spawned and haven't reaped yet.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
}

// ---------------------------------------------------------------------------
// Listening ports, from Rex's per-terminal `ports` method.

/// Lists the TCP ports every terminal's programs listen on, per session.
const PORTS_SCRIPT: &str = r#"
local terminal = "com.superlogical.terminal"
local out = {}
for _, s in ipairs(rex.call("session.list").sessions or {}) do
  rex.call("session.attach", { session_id = s.session_id })
  local view = rex.call("session.view", { session_id = s.session_id })
  rex.call("session.detach", { session_id = s.session_id })
  local ports = {}
  -- nil when the session ended after session.list.
  for _, w in ipairs(view and view.windows or {}) do
    for _, layer in ipairs(w.layers or {}) do
      for _, b in ipairs(layer.blocks or {}) do
        local r = rex.block.call(terminal, "ports", { session_id = s.session_id, block_id = b.block_id })
        for _, p in ipairs(r and r.ports or {}) do
          table.insert(ports, { port = p.port, pid = p.pid })
        end
      end
    end
  end
  table.insert(out, { label = s.label, ports = ports })
end
return { sessions = out }
"#;

#[derive(Debug, Default, Deserialize)]
struct PortsSnapshot {
    #[serde(default, deserialize_with = "list_or_empty_object")]
    sessions: Vec<SessionPorts>,
}

#[derive(Debug, Deserialize)]
struct SessionPorts {
    label: String,
    #[serde(default, deserialize_with = "list_or_empty_object")]
    ports: Vec<ListeningPort>,
}

#[derive(Debug, Deserialize)]
struct ListeningPort {
    port: u16,
    #[serde(default)]
    pid: Option<u32>,
}

/// Listening `(port, pid)` pairs by session label.
pub type SessionPortMap = HashMap<String, Vec<(u16, Option<u32>)>>;

/// Every session's listening `(port, pid)` pairs, keyed by session label.
pub fn listening_ports() -> Result<SessionPortMap, AppError> {
    let output = rex(&["do", "--json", "-e", PORTS_SCRIPT])?;
    let snapshot: PortsSnapshot = serde_json::from_str(&output)
        .map_err(|e| AppError::Rex(format!("unexpected rex ports output: {e}")))?;
    Ok(snapshot
        .sessions
        .into_iter()
        .map(|session| {
            let ports = session.ports.into_iter().map(|p| (p.port, p.pid)).collect();
            (session.label, ports)
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Agent status from Rex's program status records (OSC 7501).
//
// Claude Code and Pi report what they are doing to their terminal, and Rex
// keeps the records. Reading them replaces the hook files for those agents:
// the file worker overlays the latest native statuses on what it read.

/// Reads every session's first terminal (where its agent runs) and returns
/// the program status records it holds.
const STATUS_SCRIPT: &str = r#"
local terminal = "com.superlogical.terminal"
local out = {}
for _, s in ipairs(rex.call("session.list").sessions or {}) do
  rex.call("session.attach", { session_id = s.session_id })
  local view = rex.call("session.view", { session_id = s.session_id })
  rex.call("session.detach", { session_id = s.session_id })
  local w = (view.windows or {})[1]
  local layer = w and (w.layers or {})[1]
  local b = layer and (layer.blocks or {})[1]
  if b then
    local r = rex.block.call(terminal, "program_status", { session_id = s.session_id, block_id = b.block_id })
    table.insert(out, { label = s.label, records = r and r.records or {} })
  end
end
return { sessions = out }
"#;

#[derive(Debug, Default, Deserialize)]
struct StatusSnapshot {
    #[serde(default, deserialize_with = "list_or_empty_object")]
    sessions: Vec<SessionStatus>,
}

#[derive(Debug, Deserialize)]
struct SessionStatus {
    label: String,
    #[serde(default, deserialize_with = "list_or_empty_object")]
    records: Vec<StatusRecord>,
}

#[derive(Debug, Deserialize)]
struct StatusRecord {
    state: String,
    kind: Option<String>,
    msg: Option<String>,
}

/// The agent status a terminal's records add up to: the one that needs the
/// user most wins. `None` when nothing is reported.
fn native_status(records: &[StatusRecord]) -> Option<AgentStatus> {
    let rank = |status: AgentStatus| match status {
        AgentStatus::WaitingPermission | AgentStatus::WaitingInput => 3,
        AgentStatus::Error => 2,
        AgentStatus::Busy => 1,
        _ => 0,
    };
    records
        .iter()
        .filter_map(|record| match record.state.as_str() {
            "blocked" => Some(match record.kind.as_deref() {
                Some("permission") => AgentStatus::WaitingPermission,
                _ => AgentStatus::WaitingInput,
            }),
            "error" => Some(AgentStatus::Error),
            "working" => Some(AgentStatus::Busy),
            "done" | "idle" => Some(AgentStatus::Idle),
            _ => None,
        })
        .max_by_key(|status| rank(*status))
}

/// Widest activity text taken from a status message, in terminal columns.
const MAX_ACTIVITY_WIDTH: usize = 28;

/// The card activity the records give. A working agent's message says what
/// it is doing. A blocked record names its prompt (message, else kind), so
/// the wait isn't taken for a leftover hook file, which has no activity.
fn native_activity(records: &[StatusRecord]) -> Option<String> {
    let text = |record: &StatusRecord| {
        record
            .msg
            .as_deref()
            .map(fit_activity)
            .filter(|msg| !msg.is_empty())
    };
    if let Some(blocked) = records.iter().find(|record| record.state == "blocked") {
        let kind = blocked.kind.as_deref().map(fit_activity);
        let named = text(blocked).or(kind.filter(|kind| !kind.is_empty()));
        return Some(named.unwrap_or_else(|| "blocked".to_string()));
    }
    records
        .iter()
        .filter(|record| record.state == "working")
        .find_map(text)
}

/// `msg` without control characters, cut to `MAX_ACTIVITY_WIDTH` columns.
/// Agents write these messages, so they are free text: wide characters
/// count double, and an escape sequence would reach the terminal.
fn fit_activity(msg: &str) -> String {
    use ratatui::text::Span;
    let clean: String = msg.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim();
    if Span::raw(clean).width() <= MAX_ACTIVITY_WIDTH {
        return clean.to_string();
    }
    let mut cut = String::new();
    for c in clean.chars() {
        cut.push(c);
        if Span::raw(cut.as_str()).width() > MAX_ACTIVITY_WIDTH - 1 {
            cut.pop();
            break;
        }
    }
    format!("{}…", cut.trim_end())
}

/// Latest native status per session label: the status, when it last changed
/// (unix milliseconds) and what a working agent says it does.
type NativeStatuses = HashMap<String, (AgentStatus, u64, Option<String>)>;

fn native_statuses() -> &'static Mutex<NativeStatuses> {
    static STATUSES: OnceLock<Mutex<NativeStatuses>> = OnceLock::new();
    STATUSES.get_or_init(Default::default)
}

fn refresh_native_statuses() -> Result<(), AppError> {
    let output = rex(&["do", "--json", "-e", STATUS_SCRIPT])?;
    let snapshot: StatusSnapshot = serde_json::from_str(&output)
        .map_err(|e| AppError::Rex(format!("unexpected rex status output: {e}")))?;
    let now = crate::clock::unix_now_millis();
    let mut statuses = native_statuses().lock().unwrap_or_else(|e| e.into_inner());
    let previous = std::mem::take(&mut *statuses);
    for session in snapshot.sessions {
        let Some(status) = native_status(&session.records) else {
            continue;
        };
        let since = match previous.get(&session.label) {
            Some((old, since, _)) if *old == status => *since,
            _ => now,
        };
        let activity = native_activity(&session.records);
        statuses.insert(session.label, (status, since, activity));
    }
    Ok(())
}

/// Refresh once, then again on each signal (after a short pause that merges
/// bursts) and at least every 10 seconds, never while `suspended` is set.
fn native_status_loop(
    signal: &std::sync::mpsc::Receiver<()>,
    suspended: &std::sync::atomic::AtomicBool,
) {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::RecvTimeoutError;
    loop {
        while suspended.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        // Without fresh records, stale ones would pin cards to an old status.
        if refresh_native_statuses().is_err() {
            native_statuses()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        match signal.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(()) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
                while signal.try_recv().is_ok() {}
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Lay the native statuses over the ones read from the hook files. A
/// waiting status from the hooks stays when Rex also says waiting, because
/// it can tell a plan approval from a permission prompt.
pub fn overlay_native_statuses(statuses: &mut HashMap<String, AgentStatusInfo>) {
    let native = native_statuses().lock().unwrap_or_else(|e| e.into_inner());
    overlay(statuses, &native);
}

fn overlay(statuses: &mut HashMap<String, AgentStatusInfo>, native: &NativeStatuses) {
    for (label, (status, since, activity)) in native.iter() {
        match statuses.get_mut(label) {
            // The hook's wait names its prompt (plan approval vs.
            // permission), so it stays. One without an activity is an old
            // leftover file, and Rex's live record replaces it.
            Some(info)
                if is_waiting(info.status)
                    && is_waiting(*status)
                    && info.activity.as_deref().is_some_and(|a| !a.is_empty()) => {}
            Some(info) if info.status == *status => {
                if activity.is_some() {
                    info.activity.clone_from(activity);
                }
            }
            Some(info) => {
                info.status = *status;
                info.activity.clone_from(activity);
                info.updated_at = *since;
            }
            None => {
                statuses.insert(
                    label.clone(),
                    AgentStatusInfo {
                        status: *status,
                        activity: activity.clone(),
                        updated_at: *since,
                    },
                );
            }
        }
    }
}

fn is_waiting(status: AgentStatus) -> bool {
    matches!(
        status,
        AgentStatus::WaitingInput | AgentStatus::WaitingPermission | AgentStatus::WaitingApproval
    )
}

#[derive(Debug, Deserialize)]
struct ClientList {
    #[serde(default)]
    clients: Vec<Client>,
}

#[derive(Debug, Deserialize)]
struct Client {
    client_id: String,
    info: Option<ClientInfo>,
    session_ids: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct ClientInfo {
    kind: Option<String>,
}

/// The app client to switch: one attached to the board's session, else the
/// first app.
fn board_client(board_session: Option<&str>) -> Result<String, AppError> {
    let output = rex(&["client", "ls", "--json"])?;
    let list: ClientList = serde_json::from_str(&output)
        .map_err(|e| AppError::Rex(format!("unexpected rex client output: {e}")))?;
    pick_client(&list, board_session)
        .ok_or_else(|| AppError::Rex("no Rex app is connected".to_string()))
}

fn pick_client(list: &ClientList, board_session: Option<&str>) -> Option<String> {
    let apps: Vec<&Client> = list
        .clients
        .iter()
        .filter(|c| c.info.as_ref().and_then(|i| i.kind.as_deref()) == Some("app"))
        .collect();
    let shows_board = |client: &&Client| {
        let (Some(board), Some(ids)) = (board_session, client.session_ids.as_ref()) else {
            return false;
        };
        ids.iter().any(|id| id == board)
    };
    apps.iter()
        .copied()
        .find(shows_board)
        .or(apps.first().copied())
        .map(|client| client.client_id.clone())
}

/// Whether `error` means no `rex` binary or no running Rex server.
fn is_unreachable(error: &RunError) -> bool {
    matches!(error, RunError::Spawn { .. }) || error.stderr().contains("no Rex server is running")
}

/// Run `rex` and return its stdout, or its stderr as the error. Never
/// starts a Rex server: one no app shows would hide the agents in it.
fn rex<S: AsRef<str>>(args: &[S]) -> Result<String, AppError> {
    rex_stdout(args).map_err(|error| rex_error(&error, args))
}

/// [`rex`] with the raw error, for telling "no Rex" from a real failure.
fn rex_stdout<S: AsRef<str>>(args: &[S]) -> Result<String, RunError> {
    run::stdout(rex_command().args(args.iter().map(AsRef::as_ref)))
}

fn rex_error<S: AsRef<str>>(error: &RunError, args: &[S]) -> AppError {
    let subcommand = args.first().map(AsRef::as_ref).unwrap_or("");
    AppError::Rex(error.describe(&format!("rex {subcommand} failed")))
}

/// A `rex` command that never starts a Rex server and never reads the
/// terminal.
fn rex_command() -> Command {
    let mut command = Command::new("rex");
    command.arg("--autostart=false").stdin(Stdio::null());
    command
}

/// Have a running Rex server re-read its config. Best effort: without a
/// server, Rex reads the file when it starts.
pub fn reload_config() {
    let _ = rex(&["config", "reload"]);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SNAPSHOT: &str = r#"{"sessions":[
        {"session_id":"session:a","label":"proj-proj-1","active_window_id":"window:a2",
         "windows":[
            {"window_id":"window:a1","label":"claude","blocks":["block:a1"]},
            {"window_id":"window:a2","label":"tuicr","blocks":["block:a2","block:a3"]}]},
        {"session_id":"session:b","label":"proj-proj-2","windows":{}},
        {"session_id":"session:c","label":"Board",
         "windows":[{"window_id":"window:c1","label":"bork","blocks":["block:c1"]}]}
    ]}"#;

    fn snapshot() -> Snapshot {
        parse_snapshot(SNAPSHOT).unwrap()
    }

    #[test]
    fn opening_a_session_shows_the_tab_it_has_active() {
        // A review focuses the tuicr tab first; without the window, the
        // app goes back to whichever tab it last showed.
        let snapshot = snapshot();
        let review = snapshot.live("proj-proj-1").unwrap();
        assert_eq!(review.active_window_id.as_deref(), Some("window:a2"));
        assert_eq!(
            select_args(&review.session_id, review.active_window_id.as_deref()),
            ["session_id=session:a", "window_id=window:a2"]
        );
        assert_eq!(select_args("session:c", None), ["session_id=session:c"]);
    }

    #[test]
    fn sidebar_script_batches_moves_and_collapses() {
        let script = sidebar_script(
            &[("s:a", Some("s:b")), ("s:c", None)],
            &[("s:a", true), ("s:c", false)],
        );
        assert_eq!(
            script,
            "rex.call(\"session.move\", { session_id = \"s:a\", before_session_id = \"s:b\" })\n\
             rex.call(\"session.move\", { session_id = \"s:c\" })\n\
             rex.client.queue(\"session.collapse\", { session_id = \"s:a\" })\n\
             rex.client.queue(\"session.expand\", { session_id = \"s:c\" })\n"
        );
        assert_eq!(lua_string("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn ports_snapshot_parses_with_empty_lua_tables() {
        let snapshot: PortsSnapshot = serde_json::from_str(
            r#"{"sessions":[{"label":"a","ports":[{"port":3000,"pid":7}]},{"label":"b","ports":{}}]}"#,
        )
        .unwrap();
        assert_eq!(snapshot.sessions[0].ports[0].port, 3000);
        assert!(snapshot.sessions[1].ports.is_empty());
    }

    #[test]
    fn a_long_lived_child_does_not_keep_other_pipes_open() {
        // Another thread's pipe, caught before it was marked close-on-exec.
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);

        let mut command = Command::new("sleep");
        command.arg("5");
        without_inherited_fds(&mut command);
        let mut child = command.spawn().unwrap();

        // Once our write end is closed, the reader must see EOF while the
        // child still runs: the child holds no copy of the write end.
        unsafe { libc::close(write_fd) };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut byte = 0u8;
            let n = unsafe { libc::read(read_fd, (&raw mut byte).cast(), 1) };
            let _ = tx.send(n);
        });
        let read = rx.recv_timeout(std::time::Duration::from_secs(2));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(read, Ok(0), "the child kept the pipe's write end open");
    }

    #[test]
    fn events_are_classified() {
        assert_eq!(
            classify_event(r#"{"type":"session_created","payload":{}}"#),
            EventKind::Structure
        );
        assert_eq!(
            classify_event(
                r#"{"type":"session_event","payload":{"session_id":"s","event":{"type":"session_view_changed","payload":{}}}}"#
            ),
            EventKind::Structure
        );
        assert_eq!(
            classify_event(
                r#"{"type":"session_event","payload":{"session_id":"s","event":{"type":"block_event","payload":{"name":"program_status_changed"}}}}"#
            ),
            EventKind::Status
        );
        assert_eq!(
            classify_event(
                r#"{"type":"session_event","payload":{"session_id":"s","event":{"type":"client_connected","payload":{}}}}"#
            ),
            EventKind::Other
        );
        assert_eq!(classify_event("not json"), EventKind::Other);
    }

    fn record(state: &str, kind: Option<&str>) -> StatusRecord {
        StatusRecord {
            state: state.to_string(),
            kind: kind.map(str::to_string),
            msg: None,
        }
    }

    #[test]
    fn a_working_message_becomes_a_short_activity() {
        let working = |msg: &str| StatusRecord {
            state: "working".into(),
            kind: None,
            msg: Some(msg.into()),
        };
        assert_eq!(
            native_activity(&[working("Running cargo test")]).as_deref(),
            Some("Running cargo test")
        );
        let width = |text: &str| ratatui::text::Span::raw(text).width();
        let long = native_activity(&[working("Running a very long command that goes on and on")]);
        assert_eq!(long.as_deref().map(width), Some(MAX_ACTIVITY_WIDTH));
        assert!(long.unwrap().ends_with('…'));
        assert_eq!(native_activity(&[record("idle", None)]), None);
    }

    #[test]
    fn activity_fits_the_card_in_columns_and_drops_control_characters() {
        let width = |text: &str| ratatui::text::Span::raw(text).width();
        let wide = fit_activity(&"検".repeat(40));
        assert!(width(&wide) <= MAX_ACTIVITY_WIDTH, "{wide}");
        assert!(wide.ends_with('…'));
        assert_eq!(fit_activity("Reading\x1b[31m file\n"), "Reading[31m file");
    }

    #[test]
    fn a_live_native_wait_replaces_an_old_hook_files_wait() {
        let info = |status, activity: Option<&str>| AgentStatusInfo {
            status,
            activity: activity.map(str::to_string),
            updated_at: 1,
        };
        let native = NativeStatuses::from([
            (
                "old".to_string(),
                (AgentStatus::WaitingInput, 2, Some("question".to_string())),
            ),
            (
                "plan".to_string(),
                (AgentStatus::WaitingInput, 2, Some("question".to_string())),
            ),
        ]);
        let mut statuses = HashMap::from([
            ("old".to_string(), info(AgentStatus::WaitingApproval, None)),
            (
                "plan".to_string(),
                info(AgentStatus::WaitingApproval, Some("ExitPlanMode")),
            ),
        ]);
        overlay(&mut statuses, &native);
        // The leftover file's approval wait gives way to Rex's live one.
        assert_eq!(statuses["old"].status, AgentStatus::WaitingInput);
        assert_eq!(statuses["old"].activity.as_deref(), Some("question"));
        assert_eq!(statuses["old"].updated_at, 2);
        // The hook's more specific wait and its activity stay.
        assert_eq!(statuses["plan"].status, AgentStatus::WaitingApproval);
        assert_eq!(statuses["plan"].activity.as_deref(), Some("ExitPlanMode"));
    }

    #[test]
    fn a_native_wait_carries_an_activity() {
        // Without one, a wait reads as a leftover hook file and shows Idle.
        assert_eq!(
            native_activity(&[record("blocked", Some("question"))]).as_deref(),
            Some("question")
        );
        assert_eq!(
            native_activity(&[record("blocked", None)]).as_deref(),
            Some("blocked")
        );
        let asking = StatusRecord {
            state: "blocked".into(),
            kind: None,
            msg: Some("Pick a database".into()),
        };
        assert_eq!(
            native_activity(&[record("working", None), asking]).as_deref(),
            Some("Pick a database")
        );
    }

    #[test]
    fn records_add_up_to_the_status_that_needs_you_most() {
        assert_eq!(native_status(&[]), None);
        assert_eq!(
            native_status(&[record("done", None)]),
            Some(AgentStatus::Idle)
        );
        assert_eq!(
            native_status(&[record("working", None), record("idle", None)]),
            Some(AgentStatus::Busy)
        );
        assert_eq!(
            native_status(&[
                record("working", None),
                record("blocked", Some("permission"))
            ]),
            Some(AgentStatus::WaitingPermission)
        );
        assert_eq!(
            native_status(&[record("blocked", Some("question"))]),
            Some(AgentStatus::WaitingInput)
        );
        assert_eq!(
            native_status(&[record("error", None)]),
            Some(AgentStatus::Error)
        );
    }

    #[test]
    fn native_statuses_override_hook_files_but_keep_specific_waits() {
        let info = |status| AgentStatusInfo {
            status,
            activity: Some("Bash".into()),
            updated_at: 1,
        };
        *native_statuses().lock().unwrap() = HashMap::from([
            ("a".to_string(), (AgentStatus::Idle, 9, None)),
            ("b".to_string(), (AgentStatus::WaitingPermission, 9, None)),
            (
                "c".to_string(),
                (AgentStatus::Busy, 9, Some("Running tests".to_string())),
            ),
            ("d".to_string(), (AgentStatus::Busy, 9, None)),
        ]);
        let mut statuses = HashMap::from([
            ("a".to_string(), info(AgentStatus::Busy)),
            ("b".to_string(), info(AgentStatus::WaitingApproval)),
            ("c".to_string(), info(AgentStatus::Busy)),
            ("d".to_string(), info(AgentStatus::Busy)),
        ]);
        overlay_native_statuses(&mut statuses);
        assert_eq!(statuses["a"].status, AgentStatus::Idle);
        assert_eq!(statuses["a"].activity, None);
        assert_eq!(statuses["a"].updated_at, 9);
        assert_eq!(statuses["b"].status, AgentStatus::WaitingApproval);
        assert_eq!(statuses["c"].activity.as_deref(), Some("Running tests"));
        assert_eq!(statuses["d"].activity.as_deref(), Some("Bash"));
        native_statuses().lock().unwrap().clear();
    }

    #[test]
    fn sessions_without_windows_count_as_gone() {
        let snapshot = snapshot();
        assert!(snapshot.live("proj-proj-1").is_some());
        assert!(snapshot.live("proj-proj-2").is_none());
        assert_eq!(
            live_labels(&snapshot),
            HashSet::from(["proj-proj-1".to_string(), "Board".to_string()])
        );
    }

    #[test]
    fn an_empty_server_parses() {
        assert!(parse_snapshot(r#"{"sessions":{}}"#)
            .unwrap()
            .sessions
            .is_empty());
    }

    #[test]
    fn targets_split_on_the_first_colon_only() {
        assert_eq!(split_target("proj-proj-1"), ("proj-proj-1", None));
        assert_eq!(
            split_target("proj-proj-1:tuicr"),
            ("proj-proj-1", Some("tuicr"))
        );
        assert_eq!(
            split_target("proj-proj-1:window:a2"),
            ("proj-proj-1", Some("window:a2"))
        );
    }

    #[test]
    fn a_target_resolves_to_its_window_by_label_or_id() {
        let snapshot = snapshot();
        let (_, first) = resolve_window(&snapshot, "proj-proj-1").unwrap();
        assert_eq!(first.window_id, "window:a1");
        let (_, by_label) = resolve_window(&snapshot, "proj-proj-1:tuicr").unwrap();
        assert_eq!(by_label.window_id, "window:a2");
        let (_, by_id) = resolve_window(&snapshot, "proj-proj-1:window:a2").unwrap();
        assert_eq!(by_id.label, "tuicr");
        assert!(resolve_window(&snapshot, "proj-proj-2").is_err());
    }

    #[test]
    fn finds_the_session_holding_a_block() {
        let snapshot = snapshot();
        assert_eq!(
            snapshot.session_of_block("block:c1").unwrap().label,
            "Board"
        );
        assert!(snapshot.session_of_block("block:zz").is_none());
    }

    #[test]
    fn new_session_passes_cwd_and_env() {
        assert_eq!(
            new_session_args(
                "proj-proj-1",
                Path::new("/w"),
                &[("BORK_SESSION", "proj-proj-1")],
                None
            ),
            [
                "new",
                "proj-proj-1",
                "-c",
                "/w",
                "--env",
                "BORK_SESSION=proj-proj-1"
            ]
        );
        assert_eq!(
            new_session_args("proj-review", Path::new("/w"), &[], Some("tuicr")),
            ["new", "proj-review", "-c", "/w", "--window", "tuicr"]
        );
    }

    #[test]
    fn looks_through_shell_wrappers_to_the_agent() {
        let table = ports::parse_ps_output(
            "PID PPID COMM\n100 1 /bin/sh\n101 100 claude\n102 101 npx\n103 101 pnpm\n200 1 -zsh\n104 100 /Applications/My App/bin/tool\n",
        );
        assert_eq!(program_under_shells(100, "bash", &table), "tool");
        assert_eq!(program_under_shells(101, "claude", &table), "claude");
        assert_eq!(program_under_shells(200, "zsh", &table), "zsh");
    }

    #[test]
    fn sidebar_moves_put_agents_right_after_the_board() {
        let order = ["other", "agent-2", "board", "notes", "agent-1"];
        assert_eq!(
            plan_moves(&order, "board", &["agent-1", "agent-2"]),
            [("agent-1", Some("notes")), ("agent-2", Some("notes"))]
        );
        let settled = ["other", "board", "agent-1", "agent-2", "notes"];
        assert!(plan_moves(&settled, "board", &["agent-1", "agent-2"]).is_empty());
        assert_eq!(
            plan_moves(
                &["board", "agent-2", "agent-1"],
                "board",
                &["agent-1", "agent-2"]
            ),
            [("agent-1", None), ("agent-2", None)]
        );
        assert!(plan_moves(&["agent-1"], "board", &["agent-1"]).is_empty());
    }

    #[test]
    fn status_reports_follow_osc_7501() {
        assert_eq!(
            blocked_status("proj/x 1", "f", "fo"),
            "\x1b]7501;state=blocked:app=bork:id=proj/x_1:title=Zg==:msg=Zm8=\x1b\\"
        );
        assert_eq!(
            clear_status("proj/x-1"),
            "\x1b]7501;state=clear:id=proj/x-1\x1b\\"
        );
    }

    #[test]
    fn keeps_the_last_lines_of_a_capture() {
        assert_eq!(last_lines("a\nb\nc\n\n", 2), "b\nc");
        assert_eq!(last_lines("a\nb", 5), "a\nb");
    }

    #[test]
    fn picks_the_app_showing_the_board() {
        let list: ClientList = serde_json::from_str(
            r#"{"clients":[
                {"client_id":"client:cli","info":{"kind":"cli"},"session_ids":null},
                {"client_id":"client:other","info":{"kind":"app"},"session_ids":["session:x"]},
                {"client_id":"client:board","info":{"kind":"app"},"session_ids":["session:c"]}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            pick_client(&list, Some("session:c")).as_deref(),
            Some("client:board")
        );
        assert_eq!(pick_client(&list, None).as_deref(), Some("client:other"));
    }

    #[test]
    fn option_files_have_safe_names() {
        assert_eq!(file_safe("window:01a2-x"), "window_01a2-x");
        assert_eq!(file_safe("@bork-tuicr-mode"), "_bork-tuicr-mode");
    }

    /// Drives a real Rex server and the Rex app (needs Remote Control):
    /// orders throwaway sessions after a throwaway board.
    #[test]
    #[ignore]
    fn live_sidebar_arrangement() {
        let tag = std::process::id();
        let cwd = std::env::temp_dir();
        let names = [
            format!("bork-test-board-{tag}"),
            format!("bork-test-b-{tag}"),
            format!("bork-test-a-{tag}"),
        ];
        for name in &names {
            create_session_with_env(name, &cwd, &[]).unwrap();
        }
        let snapshot = Snapshot::load().unwrap();
        let board_block = snapshot.live(&names[0]).unwrap().windows[0].blocks[0].clone();
        std::env::set_var(REX_BLOCK_ENV, &board_block);

        let entries = [
            SidebarEntry {
                session: names[2].clone(),
                collapsed: false,
            },
            SidebarEntry {
                session: names[1].clone(),
                collapsed: true,
            },
        ];
        let result = arrange_sidebar(&entries);

        let labels: Vec<String> = Snapshot::load()
            .unwrap()
            .sessions
            .into_iter()
            .map(|s| s.label)
            .filter(|label| label.ends_with(&format!("-{tag}")))
            .collect();
        std::env::remove_var(REX_BLOCK_ENV);
        for name in &names {
            let _ = kill_session(name);
        }
        result.unwrap();
        assert_eq!(
            labels,
            [names[0].clone(), names[2].clone(), names[1].clone()]
        );
    }

    /// Drives a real Rex server: creates and kills a throwaway session.
    /// Run with `cargo test rex -- --ignored` on a machine with Rex.
    #[test]
    #[ignore]
    fn live_rex_session_roundtrip() {
        let name = format!("bork-test-{}", std::process::id());
        let cwd = std::env::temp_dir();
        // Act from another session's block, as the board does in Rex, so a
        // command missing `-s` looks in the wrong session and fails.
        let board = format!("bork-test-board-{}", std::process::id());
        create_session_with_env(&board, &cwd, &[]).unwrap();
        let board_block =
            Snapshot::load().unwrap().live(&board).unwrap().windows[0].blocks[0].clone();
        std::env::set_var(REX_BLOCK_ENV, &board_block);
        assert_eq!(
            Snapshot::load().unwrap().board().map(|s| s.label.as_str()),
            Some(board.as_str())
        );

        create_session_with_env(&name, &cwd, &[("BORK_SESSION", name.as_str())]).unwrap();
        assert!(session_exists(&name));
        assert!(create_session_with_env(&name, &cwd, &[]).is_err());
        assert!(list_sessions().contains(&name));
        assert!(is_pane_alive(&name));
        std::thread::sleep(std::time::Duration::from_secs(1));
        let command = pane_current_command(&name).unwrap_or_default();
        assert!(process::is_shell(&command), "got {command}");

        send_keys(&name, "echo \"marker-$BORK_SESSION\"").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(capture_pane_history(&name, 20).contains(&format!("marker-{name}")));

        create_command_window(&name, "envcheck", &cwd, "echo later-window; exec cat").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(capture_pane_history(&format!("{name}:envcheck"), 5).contains("later-window"));

        create_window(&name, "tuicr", &cwd).unwrap();
        assert_eq!(window_ids(&name, "tuicr").unwrap().len(), 1);
        let tuicr = format!("{name}:tuicr");
        set_window_option(&tuicr, "@mode", "pr-7").unwrap();
        assert_eq!(window_option(&tuicr, "@mode").as_deref(), Some("pr-7"));
        respawn_pane(&tuicr, &cwd).unwrap();
        select_window(&name, "tuicr").unwrap();
        let renamed = rename_windows(&[(name.clone(), "review".to_string())]).unwrap();
        assert!(renamed.is_empty(), "{renamed:?}");
        assert_eq!(window_ids(&name, "review").unwrap().len(), 1);

        assert!(!pane_pids(&name).unwrap().is_empty());
        assert!(kill_session(&name).unwrap());
        assert!(!session_exists(&name));
        std::env::remove_var(REX_BLOCK_ENV);
        assert!(kill_session(&board).unwrap());
    }
}
