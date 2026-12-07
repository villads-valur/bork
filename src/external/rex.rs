//! Rex backend for `external::mux`: agent sessions are Rex sessions, driven
//! through the `rex` CLI.
//!
//! Sessions are named by their Rex session label, and a session's pane is
//! its first window's first block, where the agent runs. A Rex session
//! outlives its last window, so a session with no windows counts as gone,
//! and creating a session reaps empty ones with its label.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::error::AppError;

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
  for _, w in ipairs(view.windows or {}) do
    local blocks = {}
    for _, layer in ipairs(w.layers or {}) do
      for _, b in ipairs(layer.blocks or {}) do
        table.insert(blocks, b.block_id)
      end
    end
    table.insert(windows, { blocks = blocks })
  end
  table.insert(out, {
    session_id = s.session_id,
    label = s.label,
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
    // Lua encodes an empty table as `{}`, not `[]`.
    #[serde(default, deserialize_with = "list_or_empty_object")]
    windows: Vec<Window>,
}

#[derive(Debug, Deserialize)]
struct Window {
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

impl Snapshot {
    fn load() -> Result<Snapshot, AppError> {
        let output = rex(&["do", "--json", "-e", SNAPSHOT_SCRIPT])?;
        parse_snapshot(&output)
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

/// The session's pane: its first window's first block.
fn resolve_pane(session: &str) -> Result<Pane, AppError> {
    pane_in(&Snapshot::load()?, session)
}

fn pane_in(snapshot: &Snapshot, session: &str) -> Result<Pane, AppError> {
    let found = snapshot
        .live(session)
        .ok_or_else(|| AppError::Rex(format!("rex session '{session}' not found")))?;
    let block = found
        .windows
        .first()
        .and_then(|window| window.blocks.first())
        .cloned()
        .ok_or_else(|| AppError::Rex(format!("rex session '{session}' has no pane")))?;
    Ok(Pane {
        session_id: found.session_id.clone(),
        block,
    })
}

// ---------------------------------------------------------------------------
// Block process info.

#[derive(Debug, Deserialize)]
struct ProcessInfo {
    child: Option<ProcessEntry>,
}

#[derive(Debug, Deserialize)]
struct ProcessEntry {
    pid: u32,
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
    let snapshot = Snapshot::load()?;
    // tmux refuses a duplicate session name; Rex would happily make two.
    if snapshot.live(name).is_some() {
        return Err(AppError::Rex(format!(
            "rex session '{name}' already exists"
        )));
    }
    reap_empty_sessions(&snapshot, name)?;
    rex(&new_session_args(name, cwd, env))?;
    Ok(())
}

fn new_session_args(name: &str, cwd: &Path, env: &[(&str, &str)]) -> Vec<String> {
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
    Ok(())
}

/// The snapshot, or `None` without Rex or its server: then there are no
/// sessions to act on, as with tmux when no server runs.
fn reachable_snapshot() -> Result<Option<Snapshot>, AppError> {
    match Snapshot::load() {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(e) if is_unreachable(&e) => Ok(None),
        Err(e) => Err(e),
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

pub fn send_keys(session: &str, keys: &str) -> Result<(), AppError> {
    let pane = resolve_pane(session)?;
    pane.run(&["send"], &["--", keys])?;
    pane.run(&["send-key"], &["enter"])?;
    Ok(())
}

/// File in bork's global config dir holding the board's Rex session ID, for
/// the `bork_board` action in the user's Rex config to switch back to.
pub const BOARD_SESSION_FILE: &str = "rex-board-session";

/// Save the Rex session the board runs in. Best effort: without it only the
/// back-to-board key stops working.
pub fn record_board_session(config_dir: &Path) {
    forget_board_session(config_dir);
    let Ok(snapshot) = Snapshot::load() else {
        return;
    };
    if let Some(board) = snapshot.board() {
        let _ = fs::write(config_dir.join(BOARD_SESSION_FILE), &board.session_id);
    }
}

/// Remove the saved board session on quit, so Ctrl+q reaches other
/// programs while no board runs.
pub fn forget_board_session(config_dir: &Path) {
    let _ = fs::remove_file(config_dir.join(BOARD_SESSION_FILE));
}

pub fn capture_pane_history(session: &str, lines: usize) -> String {
    let Ok(pane) = resolve_pane(session) else {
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
    let select = format!("session_id={}", target.session_id);
    rex(&[
        "-C",
        client.as_str(),
        "do",
        "session.select",
        select.as_str(),
    ])?;
    Ok(())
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
fn is_unreachable(error: &AppError) -> bool {
    let message = error.to_string();
    message.contains(REX_SPAWN_FAILED) || message.contains("no Rex server is running")
}

const REX_SPAWN_FAILED: &str = "failed to run rex";

/// Run `rex` and return its stdout, or its stderr as the error. Never
/// starts a Rex server: one no app shows would hide the agents in it.
fn rex<S: AsRef<str>>(args: &[S]) -> Result<String, AppError> {
    let output = Command::new("rex")
        .arg("--autostart=false")
        .args(args.iter().map(AsRef::as_ref))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| AppError::Rex(format!("{REX_SPAWN_FAILED}: {e}")))?;
    if !output.status.success() {
        return Err(AppError::Rex(format!(
            "rex {} failed: {}",
            args.first().map(AsRef::as_ref).unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SNAPSHOT: &str = r#"{"sessions":[
        {"session_id":"session:a","label":"proj-proj-1",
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
                &[("BORK_SESSION", "proj-proj-1")]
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
        send_keys(&name, "echo \"marker-$BORK_SESSION\"").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(capture_pane_history(&name, 20).contains(&format!("marker-{name}")));

        assert!(!pane_pids(&name).unwrap().is_empty());
        assert!(kill_session(&name).unwrap());
        assert!(!session_exists(&name));
        std::env::remove_var(REX_BLOCK_ENV);
        assert!(kill_session(&board).unwrap());
    }
}
