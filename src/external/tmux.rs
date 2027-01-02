use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::error::AppError;
use crate::external::run::{self, RunError};

/// Name of the tmux session that wraps the bork TUI. Dedicated so it can't
/// collide with project names.
pub const BORK_TUI_SESSION: &str = "bork-tui";

/// Forward modifier-bearing keys (Shift+Enter, Ctrl+Enter, etc.) through to
/// bork. Crossterm expects CSI-u; tmux's default xterm format emits CSI
/// 27;...~ sequences for Shift+Enter, which crossterm 0.29 does not parse.
///
/// Older tmux knows neither option, so these always go last in a
/// [`set_options`] batch.
const EXTENDED_KEYS: [(&str, &str); 2] = [
    ("extended-keys", "always"),
    ("extended-keys-format", "csi-u"),
];

/// The tmux `-t`/`-s` value for a session name or `session:window[.pane]`.
///
/// tmux matches a plain name by prefix when no session has that exact name,
/// so `bork-5` would act on `bork-51`. `=` asks for an exact match. The colon
/// is needed too: window and pane commands read `=name` as a window name and
/// fall back to another session (tmux 3.8).
fn exact_target(target: &str) -> String {
    match target.split_once(':') {
        Some((session, window)) => format!("={session}:{window}"),
        None => format!("={target}:"),
    }
}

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
    if matches!(tmux_stdout(&["-V"]), Err(RunError::Spawn { .. })) {
        return Err(AppError::Tmux("tmux is not installed".to_string()));
    }

    let session_name = project_name;

    // If the session exists but the pane process is dead (e.g. after a crash
    // or battery death), kill the stale session so we can recreate it cleanly.
    if session_exists(session_name) && !is_pane_alive(session_name) {
        let _ = kill_session(session_name);
    }

    if !session_exists(session_name) {
        let exe = std::env::current_exe()
            .map_err(|e| AppError::Tmux(format!("could not determine executable path: {e}")))?;

        tmux_run(
            &[
                "new-session",
                "-d",
                "-s",
                session_name,
                "-n",
                session_name,
                exe.to_str().unwrap_or("bork"),
            ],
            session_name,
        )?;

        // Ctrl+q (scoped to this tmux server, not the user's outer tmux)
        // detaches an agent session, but the board handles the key itself.
        let on_board = format!("#{{==:#{{session_name}},{session_name}}}");
        let target = exact_target(session_name);
        let mut commands = set_option_commands(
            &target,
            &[
                // Hide the tmux status bar so our ratatui footer is the only chrome
                ("status", "off"),
                // Forward terminal title changes to the outer terminal (e.g. Ghostty tab title)
                ("set-titles", "on"),
                ("set-titles-string", "#{pane_title}"),
            ],
        );
        commands.push(vec![
            "bind-key",
            "-n",
            "C-q",
            "if-shell",
            "-F",
            &on_board,
            "send-keys C-q",
            "detach-client",
        ]);
        commands.extend(set_option_commands(&target, &EXTENDED_KEYS));
        tmux_batch(&commands);
    }

    // Verify the session is alive. If the inner bork crashed (e.g. lock
    // contention), the session may already be gone.
    if !session_exists(session_name) {
        return Err(AppError::Tmux(format!(
            "bork failed to start inside tmux session '{session_name}'. \
             Check .bork/bork.pid for a stale lock file."
        )));
    }

    // Attach to the session (blocks until user detaches). Not through
    // `tmux_run`: the exit code is passed on.
    let status = tmux()
        .args(["attach", "-t", &exact_target(session_name)])
        .status()
        .map_err(|e| {
            AppError::Tmux(format!("failed to attach to session '{session_name}': {e}"))
        })?;

    Ok(EnsureResult::Wrapped {
        exit_code: status.code().unwrap_or(0),
    })
}

/// False when bork was started inside the user's own tmux.
pub fn runs_in_wrapper_session() -> bool {
    current_session_name().as_deref() == Some(BORK_TUI_SESSION)
}

pub fn detach_wrapper_clients() {
    let _ = tmux_run(
        &["detach-client", "-s", &exact_target(BORK_TUI_SESSION)],
        BORK_TUI_SESSION,
    );
}

fn current_session_name() -> Option<String> {
    let pane = std::env::var("TMUX_PANE").ok()?;
    let name = tmux_stdout(&["display-message", "-p", "-t", &pane, "#{session_name}"]).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

pub fn session_exists(name: &str) -> bool {
    tmux_stdout(&["has-session", "-t", &exact_target(name)]).is_ok()
}

/// Check whether the first pane's process is still alive.
/// After a crash or battery death, the tmux session may survive but the
/// process inside it (bork) is dead. tmux marks this with `pane_dead`.
pub fn is_pane_alive(session: &str) -> bool {
    let target = exact_target(&format!("{session}:0.0"));
    // pane_dead is "1" when the process has exited, "0" when alive
    tmux_stdout(&["display-message", "-t", &target, "-p", "#{pane_dead}"])
        .is_ok_and(|value| value.trim() != "1")
}

/// List all tmux session names. Used by the background status worker.
pub fn list_sessions() -> HashSet<String> {
    tmux_stdout(&["list-sessions", "-F", "#{session_name}"])
        .map(|stdout| stdout.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// When a session was created and last looked at, in seconds since the epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTimes {
    pub created: u64,
    /// `now` while a client is attached, else its last attach (0 when it
    /// never had one).
    pub seen: u64,
}

/// Every session with its times (one tmux call).
pub fn list_session_times(now: u64) -> HashMap<String, SessionTimes> {
    let format =
        "#{session_name}\t#{session_attached}\t#{session_last_attached}\t#{session_created}";
    tmux_stdout(&["list-sessions", "-F", format])
        .map(|stdout| parse_session_times(&stdout, now))
        .unwrap_or_default()
}

fn parse_session_times(stdout: &str, now: u64) -> HashMap<String, SessionTimes> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let name = fields.next().filter(|name| !name.is_empty())?;
            let attached = fields.next().is_some_and(|clients| clients.trim() != "0");
            let mut time = || fields.next().and_then(|at| at.trim().parse::<u64>().ok());
            let last_attached = time().unwrap_or(0);
            let created = time().unwrap_or(0);
            let seen = if attached { now } else { last_attached };
            Some((name.to_string(), SessionTimes { created, seen }))
        })
        .collect()
}

/// Sessions whose first pane is back at its shell with nothing running in
/// it: the agent bork started there has exited. Empty when the process
/// table can't be read, so a failed `ps` never reports an exit.
pub fn sessions_at_a_shell() -> HashSet<String> {
    let format = "#{session_name}\t#{window_index}\t#{pane_index}\t#{pane_pid}";
    let Ok(stdout) = tmux_stdout(&["list-panes", "-a", "-F", format]) else {
        return HashSet::new();
    };
    let parents: HashSet<u32> = crate::external::ports::build_process_table()
        .values()
        .map(|process| process.ppid)
        .collect();
    childless_first_panes(&stdout, &parents)
}

fn childless_first_panes(stdout: &str, parents: &HashSet<u32>) -> HashSet<String> {
    if parents.is_empty() {
        return HashSet::new();
    }
    first_panes(stdout)
        .into_iter()
        .filter_map(|(session, pid)| Some((session, pid.parse().ok()?)))
        .filter(|(_, pid)| !parents.contains(pid))
        .map(|(session, _)| session.to_string())
        .collect()
}

/// The pane each session was created with, where its agent runs. Reads lines
/// of `session, window index, pane index, <field>` and gives that field.
fn first_panes(stdout: &str) -> HashMap<&str, &str> {
    let mut first: HashMap<&str, ((u32, u32), &str)> = HashMap::new();
    for line in stdout.lines() {
        let mut fields = line.split('\t');
        let (Some(session), Some(window), Some(pane), Some(field)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(window), Ok(pane)) = (window.parse(), pane.parse()) else {
            continue;
        };
        let candidate = ((window, pane), field);
        let lowest = first.entry(session).or_insert(candidate);
        if candidate.0 < lowest.0 {
            *lowest = candidate;
        }
    }
    first
        .into_iter()
        .map(|(session, (_, field))| (session, field))
        .collect()
}

pub fn create_session(name: &str, cwd: &Path) -> Result<(), AppError> {
    create_session_with_env(name, cwd, &[], None)
}

/// Like `create_session`, but the session's shells start with `env` set, so a
/// command typed into the pane later (say `claude -r` after the agent exits)
/// inherits it too. A `window` name also switches off `automatic-rename` for
/// the first window, so it keeps that name whatever runs in it.
pub fn create_session_with_env(
    name: &str,
    cwd: &Path,
    env: &[(&str, &str)],
    window: Option<&str>,
) -> Result<(), AppError> {
    let env_args: Vec<String> = env
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    let mut args = vec![
        "new-session",
        "-d",
        "-s",
        name,
        "-c",
        cwd.to_str().unwrap_or("."),
    ];
    for env_arg in &env_args {
        args.extend(["-e", env_arg]);
    }
    if let Some(window) = window {
        args.extend(["-n", window]);
    }
    tmux_run(&args, name)?;

    // Show a minimal status bar with detach hint
    let mut options = vec![
        ("status", "on"),
        ("status-style", "bg=default,fg=colour8"),
        ("status-left", ""),
        ("status-right", " Ctrl+q: back to board "),
        ("status-right-style", "bg=default,fg=colour8"),
        ("status-justify", "right"),
    ];
    options.extend(EXTENDED_KEYS);
    set_options(name, &options);

    Ok(())
}

/// Best-effort `tmux set-option` for several session options in one tmux
/// process. Failures are ignored (styling and key options are non-critical),
/// but tmux stops at the first option it rejects, so anything an older tmux
/// may not know goes last.
pub(super) fn set_options(session_name: &str, options: &[(&str, &str)]) {
    tmux_batch(&set_option_commands(&exact_target(session_name), options));
}

fn set_option_commands<'a>(
    exact_session: &'a str,
    options: &[(&'a str, &'a str)],
) -> Vec<Vec<&'a str>> {
    options
        .iter()
        .map(|(option, value)| vec!["set-option", "-t", exact_session, option, value])
        .collect()
}

/// Kill a tmux session. Returns whether a live session was killed; a missing
/// session (or missing tmux entirely) is `Ok(false)`.
///
/// Issue sessions should go through `agent::terminate_session` instead,
/// which also sweeps processes the agent leaked — calling this directly for
/// an issue session reintroduces orphan leaks.
pub fn kill_session(name: &str) -> Result<bool, AppError> {
    match tmux_stdout(&["kill-session", "-t", &exact_target(name)]) {
        Ok(_) => Ok(true),
        Err(error) if is_missing_target(&error) => Ok(false),
        Err(error) => Err(tmux_error(error, "kill-session", name)),
    }
}

/// Return the shell PID for every pane in a session. Missing sessions are an
/// empty set so termination remains idempotent.
#[cfg_attr(test, allow(dead_code))]
pub fn pane_pids(name: &str) -> Result<Vec<i32>, AppError> {
    let target = exact_target(name);
    match tmux_stdout(&["list-panes", "-s", "-t", &target, "-F", "#{pane_pid}"]) {
        Ok(stdout) => Ok(stdout
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()),
        Err(error) if is_missing_target(&error) => Ok(Vec::new()),
        Err(error) => Err(tmux_error(error, "list-panes", name)),
    }
}

/// The pane shell PIDs of every session, by session name (one tmux call).
/// Empty when tmux has no server running.
pub fn all_pane_pids() -> HashMap<String, Vec<u32>> {
    let Ok(stdout) = tmux_stdout(&["list-panes", "-a", "-F", "#{session_name} #{pane_pid}"]) else {
        return HashMap::new();
    };
    parse_all_pane_pids(&stdout)
}

/// Session names can hold spaces, so the PID is the part after the last one.
fn parse_all_pane_pids(stdout: &str) -> HashMap<String, Vec<u32>> {
    let mut panes: HashMap<String, Vec<u32>> = HashMap::new();
    for line in stdout.lines() {
        let Some((session, pid)) = line.rsplit_once(' ') else {
            continue;
        };
        if let Ok(pid) = pid.parse() {
            panes.entry(session.to_string()).or_default().push(pid);
        }
    }
    panes
}

/// A missing session, or no tmux at all: no session to act on, which callers
/// treat as "nothing to do" (CLI subcommands must keep working without tmux).
fn is_missing_target(error: &RunError) -> bool {
    error.is_not_installed() || is_missing_session_error(error.stderr())
}

/// Whether tmux's stderr means "the target does not exist", which callers
/// treat as "nothing to do" rather than a failure.
///
/// tmux words this per command, not per target: `kill-session` says "can't
/// find session" while `list-panes -s -t <session>` resolves the target
/// through its window layer and says "can't find window" (tmux 3.7c). Missing
/// the latter makes a dead session look like a hard error, which is enough to
/// wedge a card that can then never be deleted.
///
/// No server means no session either. tmux says "no server running" when
/// the socket is left over from a server that quit, and "error connecting
/// to <socket> (No such file or directory)" when none was ever started.
/// Other connection errors (no permission) stay failures.
fn is_missing_session_error(stderr: &str) -> bool {
    stderr.contains("can't find session")
        || stderr.contains("can't find window")
        || stderr.contains("session not found")
        || stderr.contains("no server running")
        || (stderr.contains("error connecting to")
            && stderr.contains("(No such file or directory)"))
}

pub fn send_keys(session: &str, keys: &str) -> Result<(), AppError> {
    tmux_run(
        &["send-keys", "-t", &exact_target(session), keys, "Enter"],
        session,
    )
}

/// Paste `text` in the agent's pane without sending it. A bracketed paste
/// (`-p`) keeps line breaks from sending the message in pieces.
pub fn paste_to_agent(session: &str, text: &str) -> Result<(), AppError> {
    let pane = agent_pane(session)?;
    // Someone scrolled back: keys would move the copy mode cursor. Fails
    // harmlessly when the pane isn't in a mode.
    let _ = tmux_run(&["copy-mode", "-q", "-t", &pane], session);
    let buffer = format!("bork-tell-{}-{session}", std::process::id());
    tmux_run(&["set-buffer", "-b", &buffer, "--", text], session)?;
    tmux_run(
        &["paste-buffer", "-d", "-p", "-b", &buffer, "-t", &pane],
        session,
    )
}

pub fn press_enter(session: &str) -> Result<(), AppError> {
    let pane = agent_pane(session)?;
    tmux_run(&["send-keys", "-t", &pane, "Enter"], session)
}

/// Id (`%3`) of the agent's pane. The session's own target is whichever
/// window was last open.
fn agent_pane(session: &str) -> Result<String, AppError> {
    let format = "#{session_name}\t#{window_index}\t#{pane_index}\t#{pane_id}";
    let target = exact_target(session);
    let stdout = tmux_stdout(&["list-panes", "-s", "-t", &target, "-F", format])
        .map_err(|error| tmux_error(error, "list-panes", session))?;
    first_panes(&stdout)
        .get(session)
        .map(|id| id.to_string())
        .ok_or_else(|| AppError::Tmux(format!("session '{session}' has no pane")))
}

pub fn create_command_window(
    session: &str,
    name: &str,
    cwd: &Path,
    command: &str,
) -> Result<(), AppError> {
    tmux_run(
        &[
            "new-window",
            "-t",
            &exact_target(session),
            "-n",
            name,
            "-c",
            cwd.to_str().unwrap_or("."),
            command,
        ],
        &format!("{session}:{name}"),
    )
}

pub fn create_window(session: &str, window_name: &str, cwd: &Path) -> Result<(), AppError> {
    tmux_run(
        &[
            "new-window",
            "-d",
            "-t",
            &exact_target(session),
            "-n",
            window_name,
            "-c",
            cwd.to_str().unwrap_or("."),
        ],
        &format!("{session}:{window_name}"),
    )
}

/// Ids (`@3`) of `session`'s windows named `name`, in index order. Targeting
/// by id keeps working when two windows share the name.
pub fn window_ids(session: &str, name: &str) -> Result<Vec<String>, AppError> {
    let stdout = tmux_stdout(&[
        "list-windows",
        "-t",
        &exact_target(session),
        "-F",
        "#{window_id} #{window_name}",
    ])
    .map_err(|error| tmux_error(error, "list-windows", session))?;

    Ok(stdout
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, window_name)| *window_name == name)
        .map(|(id, _)| id.to_string())
        .collect())
}

/// A window's user option (`@name`), or `None` when unset.
pub fn window_option(target: &str, option: &str) -> Option<String> {
    let exact = exact_target(target);
    let value = tmux_stdout(&["show-options", "-w", "-q", "-v", "-t", &exact, option]).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

pub fn set_window_option(target: &str, option: &str, value: &str) -> Result<(), AppError> {
    let exact = exact_target(target);
    tmux_run(&["set-option", "-w", "-t", &exact, option, value], target)
}

/// Kill whatever runs in `target`'s pane and start a fresh shell in `cwd`.
pub fn respawn_pane(target: &str, cwd: &Path) -> Result<(), AppError> {
    tmux_run(
        &[
            "respawn-pane",
            "-k",
            "-t",
            &exact_target(target),
            "-c",
            cwd.to_str().unwrap_or("."),
        ],
        target,
    )
}

/// The foreground command of `target`'s active pane, e.g. `zsh` or `tuicr`.
pub fn pane_current_command(target: &str) -> Option<String> {
    tmux_stdout(&[
        "display-message",
        "-p",
        "-t",
        &exact_target(target),
        "#{pane_current_command}",
    ])
    .ok()
    .map(|stdout| stdout.trim().to_string())
}

/// Rename `session`'s current window. An explicit name also switches off
/// tmux's `automatic-rename` for that window, so the name survives the
/// command inside it exiting.
pub fn rename_window(session: &str, window_name: &str) -> Result<(), AppError> {
    tmux_run(
        &["rename-window", "-t", &exact_target(session), window_name],
        session,
    )
}

pub fn select_window(session: &str, window_name: &str) -> Result<(), AppError> {
    let target = format!("{session}:{window_name}");
    tmux_run(&["select-window", "-t", &exact_target(&target)], &target)
}

/// Open a session as a tmux popup overlay (95% of the screen).
/// This blocks until the user detaches or the popup closes. Only works
/// inside tmux, use [`attach`] elsewhere.
pub fn open_popup(session: &str, title: &str) -> Result<(), AppError> {
    let attach_cmd = format!("tmux attach -t {}", shell_escape(&exact_target(session)));
    let popup_title = popup_border_title(title, runs_in_wrapper_session());

    tmux_run(
        &[
            "display-popup",
            "-E",
            "-w",
            "95%",
            "-h",
            "95%",
            "-T",
            &popup_title,
            &attach_cmd,
        ],
        session,
    )
}

/// Show a session in the whole terminal, until the user detaches.
pub fn attach(session: &str) -> Result<(), AppError> {
    tmux_run(&["attach", "-t", &exact_target(session)], session)
}

/// The popup's border title. Ctrl+q is only bound in the wrapper session's
/// server, so the way back is only named there.
fn popup_border_title(title: &str, in_wrapper: bool) -> String {
    if in_wrapper {
        format!(" {title} · Ctrl+q: back to board ")
    } else {
        format!(" {title} ")
    }
}

fn shell_escape(s: &str) -> String {
    // Simple escaping: wrap in single quotes, escape any internal single quotes
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Run `tmux <args>` for its effect, keeping the terminal for commands that
/// take it over (`attach`, `display-popup`). `target` names what the command
/// acts on in the error.
///
/// Every tmux command that only has to succeed goes through here; ones whose
/// output or stderr is read go through [`tmux_stdout`].
fn tmux_run(args: &[&str], target: &str) -> Result<(), AppError> {
    run::status(tmux().args(args).stderr(Stdio::null()))
        .map_err(|error| tmux_error(error, args.first().copied().unwrap_or(""), target))
}

/// Run `tmux <args>` and return its stdout, untrimmed.
fn tmux_stdout(args: &[&str]) -> Result<String, RunError> {
    run::stdout(tmux().args(args))
}

/// Best-effort: run several tmux commands in one process, as tmux's own
/// `a ; b ; c`. tmux stops at the first command that fails.
fn tmux_batch(commands: &[Vec<&str>]) {
    let mut command = tmux();
    for (index, args) in commands.iter().enumerate() {
        if index > 0 {
            command.arg(";");
        }
        command.args(args);
    }
    let _ = run::status(command.stderr(Stdio::null()));
}

fn tmux_error(error: RunError, subcommand: &str, target: &str) -> AppError {
    AppError::Tmux(error.describe(&format!("tmux {subcommand} failed for '{target}'")))
}

#[cfg(not(test))]
fn tmux() -> Command {
    Command::new("tmux")
}

// Tests run against a tmux server of their own so they never touch the
// developer's real sessions. An explicit -S also overrides $TMUX.
#[cfg(test)]
fn tmux() -> Command {
    let dir = test_scratch_dir();
    let mut command = Command::new("tmux");
    command.arg("-S").arg(dir.join(test_server::SOCKET));
    command.arg("-f").arg(dir.join(test_server::CONFIG_FILE));
    command
}

#[cfg(test)]
pub(crate) fn tmux_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| tmux_stdout(&["-V"]).is_ok())
}

/// Removed when the test process ends.
#[cfg(test)]
pub(super) fn test_scratch_dir() -> &'static Path {
    &test_server::get().dir
}

/// One tmux server per test process. A watchdog kills it when the process
/// ends, a failed or killed run included.
#[cfg(test)]
mod test_server {
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::OnceLock;

    pub(super) const SOCKET: &str = "socket";
    pub(super) const CONFIG_FILE: &str = "tmux.conf";

    pub(super) struct TestServer {
        pub dir: PathBuf,
        // Keeps the watchdog's stdin open until the process exits.
        _watchdog: Child,
    }

    // The developer's login shell is slow to start, and their PATH has real
    // tools (an installed `tuicr`) that a test typing the name would start.
    // No prompt: dash prints it in front of the output of a command typed
    // before the shell was ready, so the first line would read `$ output`.
    // `exit-empty off`: the server would otherwise quit when a test kills
    // the last session, and a `new-session` from another test that reaches
    // it at that moment fails.
    const CONFIG: &str = "set -g default-shell /bin/sh\n\
        set -g default-command 'PATH=/usr/bin:/bin PS1= exec /bin/sh'\n\
        set -g exit-empty off\n";

    // `read` returns when the test process dies and its end of stdin closes.
    const WATCHDOG: &str = "trap '' INT TERM HUP\n\
        read -r _\n\
        tmux -S \"$1/$2\" kill-server 2>/dev/null\n\
        rm -rf -- \"$1\"\n";

    pub(super) fn get() -> &'static TestServer {
        static SERVER: OnceLock<TestServer> = OnceLock::new();
        SERVER.get_or_init(start)
    }

    fn start() -> TestServer {
        use std::os::unix::process::CommandExt;

        let dir = std::env::temp_dir().join(format!("bork-test-tmux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(CONFIG_FILE), CONFIG).unwrap();

        let watchdog = Command::new("/bin/sh")
            .args(["-c", WATCHDOG, "sh"])
            .arg(&dir)
            .arg(SOCKET)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Out of reach of a Ctrl+C on the test run.
            .process_group(0)
            .spawn()
            .unwrap();

        // Started here, once, so two tests never race to start it. Fails
        // without tmux, and those tests skip themselves.
        let _ = Command::new("tmux")
            .arg("-S")
            .arg(dir.join(SOCKET))
            .arg("-f")
            .arg(dir.join(CONFIG_FILE))
            .arg("start-server")
            .stderr(Stdio::null())
            .status();

        TestServer {
            dir,
            _watchdog: watchdog,
        }
    }
}

#[cfg(test)]
pub(super) fn active_window_name(session: &str) -> Option<String> {
    let target = exact_target(session);
    tmux_stdout(&["display-message", "-p", "-t", &target, "#{window_name}"])
        .ok()
        .map(|stdout| stdout.trim().to_string())
}

#[cfg(test)]
pub(super) fn window_names(session: &str) -> Vec<String> {
    let target = exact_target(session);
    tmux_stdout(&["list-windows", "-t", &target, "-F", "#{window_name}"])
        .map(|stdout| stdout.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// The last `lines` lines of `target`'s pane, scrollback included, with
/// wrapped lines joined and the blank rows below the cursor dropped. Empty
/// when the pane can't be read.
pub fn capture_pane_history(target: &str, lines: usize) -> String {
    let start = format!("-{lines}");
    let target = exact_target(target);
    tmux_stdout(&["capture-pane", "-p", "-J", "-S", &start, "-t", &target])
        .map(|stdout| stdout.trim_end().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
pub(super) fn capture_pane(target: &str) -> String {
    tmux_stdout(&["capture-pane", "-p", "-t", &exact_target(target)]).unwrap_or_default()
}

/// Kills a test's session when dropped, so a failed assertion doesn't leave
/// it on the test server.
#[cfg(test)]
pub(crate) struct KillOnDrop<'a>(pub &'a str);

#[cfg(test)]
impl Drop for KillOnDrop<'_> {
    fn drop(&mut self) {
        let _ = kill_session(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::wait_until;

    #[test]
    fn a_session_was_last_seen_now_while_attached_else_at_its_last_attach() {
        let stdout = "bork-bork-1\t1\t100\t50\nbork-bork-2\t0\t200\t60\nbork-bork-3\t0\t\t70\n\n";
        let times = |created, seen| SessionTimes { created, seen };

        assert_eq!(
            parse_session_times(stdout, 900),
            HashMap::from([
                ("bork-bork-1".to_string(), times(50, 900)),
                ("bork-bork-2".to_string(), times(60, 200)),
                // Created detached and never opened.
                ("bork-bork-3".to_string(), times(70, 0)),
            ])
        );
    }

    #[test]
    fn a_session_is_at_a_shell_when_nothing_runs_in_its_first_pane() {
        // bork-1: agent running. bork-2: back at the shell, while a second
        // window still runs something. bork-3: agent pane is window 1.
        let panes = "bork-1\t0\t0\t100\nbork-2\t1\t0\t201\nbork-2\t0\t0\t200\nbork-3\t1\t0\t300\n";
        let parents = HashSet::from([100, 201]);

        assert_eq!(
            childless_first_panes(panes, &parents),
            HashSet::from(["bork-2".to_string(), "bork-3".to_string()])
        );
        // No process table: nothing is reported as exited.
        assert_eq!(
            childless_first_panes(panes, &HashSet::new()),
            HashSet::new()
        );
    }

    #[test]
    fn the_popup_title_names_the_way_back_only_where_ctrl_q_is_bound() {
        assert_eq!(
            popup_border_title("bork-1: Fix it", true),
            " bork-1: Fix it · Ctrl+q: back to board "
        );
        assert_eq!(
            popup_border_title("bork-1: Fix it", false),
            " bork-1: Fix it "
        );
    }

    fn wait_for_history(
        session: &str,
        lines: usize,
        what: &str,
        found: impl Fn(&str) -> bool,
    ) -> String {
        let history = std::cell::RefCell::new(String::new());
        wait_until(
            || {
                format!(
                    "{what} in session '{session}', pane shows:\n{}",
                    history.borrow()
                )
            },
            || {
                history.replace(capture_pane_history(session, lines));
                found(&history.borrow())
            },
        );
        history.into_inner()
    }

    /// Like issue 51's session next to a missing one for issue 5.
    fn only_a_longer_named_session(name: &str) -> String {
        let longer = format!("{name}1");
        create_session(&longer, &std::env::temp_dir()).unwrap();
        longer
    }

    #[test]
    fn a_missing_session_is_not_found_through_a_longer_name() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let name = format!("bork-exact-find-{}-5", std::process::id());
        let longer = only_a_longer_named_session(&name);
        let _cleanup = KillOnDrop(&longer);

        assert!(session_exists(&longer));
        assert!(!session_exists(&name));
        assert_eq!(pane_pids(&name).unwrap(), Vec::<i32>::new());
        assert!(window_ids(&name, "tuicr").is_err());
    }

    #[test]
    fn killing_a_missing_session_leaves_a_longer_named_one_alone() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let name = format!("bork-exact-kill-{}-5", std::process::id());
        let longer = only_a_longer_named_session(&name);
        let _cleanup = KillOnDrop(&longer);

        assert!(!kill_session(&name).unwrap());
        assert!(session_exists(&longer));
    }

    #[test]
    fn commands_for_a_missing_session_do_not_reach_a_longer_named_one() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let name = format!("bork-exact-act-{}-5", std::process::id());
        let longer = only_a_longer_named_session(&name);
        let _cleanup = KillOnDrop(&longer);
        let cwd = std::env::temp_dir();

        assert!(send_keys(&name, "echo typed-into-the-wrong-session").is_err());
        assert!(create_window(&name, "stray", &cwd).is_err());
        assert!(rename_window(&name, "stray").is_err());
        assert!(select_window(&name, "0").is_err());
        assert!(set_window_option(&format!("{name}:0"), "@stray", "1").is_err());
        assert!(respawn_pane(&format!("{name}:0"), &cwd).is_err());
        set_options(&name, &[("status-left", "stray")]);

        assert_eq!(capture_pane_history(&name, 50), "");
        assert_eq!(session_option(&longer, "status-left"), "");
        assert_eq!(window_option(&format!("{longer}:0"), "@stray"), None);
        let windows = window_names(&longer);
        assert_eq!(windows.len(), 1, "{windows:?}");
        assert_ne!(windows[0], "stray");
        assert!(!capture_pane_history(&longer, 50).contains("typed-into-the-wrong-session"));
    }

    #[test]
    fn windows_of_a_session_are_reached_by_name_and_by_id() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = format!("bork-exact-windows-{}", std::process::id());
        let cwd = std::env::temp_dir();
        create_session(&session, &cwd).unwrap();
        let _cleanup = KillOnDrop(&session);
        rename_window(&session, "first").unwrap();
        create_window(&session, "second", &cwd).unwrap();
        let ids = window_ids(&session, "second").unwrap();
        assert_eq!(ids.len(), 1, "{ids:?}");

        set_window_option(&format!("{session}:{}", ids[0]), "@mark", "by-id").unwrap();
        assert_eq!(
            window_option(&format!("{session}:second"), "@mark").as_deref(),
            Some("by-id")
        );
        assert_eq!(active_window_name(&session).as_deref(), Some("first"));
        select_window(&session, &ids[0]).unwrap();
        assert_eq!(active_window_name(&session).as_deref(), Some("second"));
        assert!(is_pane_alive(&session));
    }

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
    fn a_message_goes_to_the_agents_pane_and_waits_for_enter() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = format!("bork-tell-{}", std::process::id());
        let cwd = std::env::temp_dir();
        create_session(&session, &cwd).unwrap();
        let _cleanup = KillOnDrop(&session);
        // The user is looking at another window of the session.
        create_window(&session, "other", &cwd).unwrap();
        select_window(&session, "other").unwrap();

        paste_to_agent(&session, "echo told-$((40 + 2))").unwrap();
        let first = format!("{session}:0");
        wait_for_history(&first, 50, "the pasted text", |h| h.contains("echo told-"));
        assert!(!capture_pane_history(&first, 50).contains("told-42"));

        press_enter(&session).unwrap();
        wait_for_history(&first, 50, "the output", |h| h.contains("told-42"));
        let other = capture_pane_history(&format!("{session}:other"), 50);
        assert!(!other.contains("told-"), "{other}");
    }

    #[test]
    fn commands_typed_into_the_pane_later_see_the_session_env() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = format!("bork-env-{}", std::process::id());
        let cwd = std::env::temp_dir();
        create_session_with_env(&session, &cwd, &[("BORK_SESSION", "bork-bork-7")], None).unwrap();
        let _cleanup = KillOnDrop(&session);
        send_keys(&session, "sh -c 'echo seen-$BORK_SESSION'").unwrap();
        let history = wait_for_history(&session, 50, "the echoed BORK_SESSION", |history| {
            history.lines().any(|line| line.starts_with("seen-"))
        });

        assert!(
            history.lines().any(|line| line == "seen-bork-bork-7"),
            "{history}"
        );
    }

    #[test]
    fn a_session_created_with_a_window_name_keeps_it() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = format!("bork-window-name-{}", std::process::id());
        let cwd = std::env::temp_dir();
        create_session_with_env(&session, &cwd, &[], Some("Claude")).unwrap();
        let _cleanup = KillOnDrop(&session);
        let names = window_names(&session);
        let target = exact_target(&session);
        let auto_rename = tmux_stdout(&["show-options", "-wv", "-t", &target, "automatic-rename"]);

        assert_eq!(names, vec!["Claude"]);
        assert_eq!(auto_rename.unwrap().trim(), "off");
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
        let _cleanup = KillOnDrop(&session);
        // More lines than the pane is tall, so the first ones are in scrollback.
        send_keys(
            &session,
            "for i in $(seq 1 120); do echo line-$i; done; echo all-done",
        )
        .unwrap();
        let history = wait_for_history(&session, 200, "the loop's 'all-done' line", |history| {
            history.lines().any(|line| line == "all-done")
        });

        assert!(history.lines().any(|line| line == "line-1"), "{history}");
        assert!(history.lines().any(|line| line == "line-120"), "{history}");
        assert!(!history.ends_with('\n'), "{history:?}");
    }

    #[test]
    fn pane_history_of_a_missing_session_is_empty() {
        assert_eq!(capture_pane_history("bork-no-such-session", 200), "");
    }

    fn session_option(session: &str, option: &str) -> String {
        tmux_stdout(&["show-options", "-v", "-t", &exact_target(session), option])
            .unwrap_or_default()
            .trim_end_matches('\n')
            .to_string()
    }

    #[test]
    fn a_new_session_gets_its_status_bar_options() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = format!("bork-options-{}", std::process::id());
        create_session(&session, &std::env::temp_dir()).unwrap();
        let _cleanup = KillOnDrop(&session);
        let options: Vec<String> = [
            "status",
            "status-style",
            "status-left",
            "status-right",
            "status-right-style",
            "status-justify",
        ]
        .iter()
        .map(|option| session_option(&session, option))
        .collect();

        assert_eq!(
            options,
            [
                "on",
                "bg=default,fg=colour8",
                "",
                " Ctrl+q: back to board ",
                "bg=default,fg=colour8",
                "right",
            ]
        );
    }

    #[test]
    fn an_option_tmux_rejects_keeps_the_ones_before_it() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = format!("bork-partial-{}", std::process::id());
        create_session(&session, &std::env::temp_dir()).unwrap();
        let _cleanup = KillOnDrop(&session);
        set_options(
            &session,
            &[
                ("status-left", "kept"),
                ("bork-no-such-option", "x"),
                ("status-right", "skipped"),
            ],
        );
        let left = session_option(&session, "status-left");
        let right = session_option(&session, "status-right");

        assert_eq!(left, "kept");
        assert_eq!(right, " Ctrl+q: back to board ");
    }

    #[test]
    fn pane_pids_are_grouped_by_session() {
        let panes = parse_all_pane_pids("bork-1 101\nbork-1 102\nmy session 7\nbroken\nx y\n");
        assert_eq!(panes.len(), 2);
        assert_eq!(panes["bork-1"], [101, 102]);
        assert_eq!(panes["my session"], [7]);
    }

    #[test]
    fn all_pane_pids_uses_the_private_test_server() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let session = format!("bork-allpanes-{}", std::process::id());
        create_session(&session, &std::env::temp_dir()).unwrap();
        let _cleanup = KillOnDrop(&session);
        let all = all_pane_pids();
        let own = pane_pids(&session).unwrap();

        let own: Vec<u32> = own.into_iter().map(|pid| pid as u32).collect();
        assert!(!own.is_empty());
        assert_eq!(all.get(&session), Some(&own));
    }

    #[test]
    fn a_failed_command_names_the_subcommand_and_target() {
        if !tmux_available() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let error = send_keys("bork-no-such-session", "ls").unwrap_err();
        assert_eq!(
            error.to_string(),
            AppError::Tmux("tmux send-keys failed for 'bork-no-such-session'".into()).to_string()
        );

        let error = window_ids("bork-no-such-session", "tuicr")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("tmux list-windows failed for 'bork-no-such-session': "),
            "{error}"
        );
    }

    #[test]
    fn a_server_that_was_never_started_has_no_sessions() {
        // What `has-session`, `kill-session` and `list-panes` all print when
        // the socket doesn't exist (tmux 3.5a on Linux and 3.8 on macOS).
        assert!(is_missing_session_error(
            "error connecting to /private/tmp/tmux-501/default (No such file or directory)"
        ));
    }

    #[test]
    fn connection_errors_are_not_treated_as_missing_sessions() {
        assert!(!is_missing_session_error(
            "error connecting to /tmp/tmux/default (Operation not permitted)"
        ));
    }
}
