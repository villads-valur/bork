use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::event_hooks::HookEvent;
use crate::global_config::global_config_dir;
use crate::toml_lite::{self, Table};
use crate::types::{AgentKind, AgentMode, DeletedIssue, Issue};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub project_name: String,
    pub project_root: PathBuf,
    pub agent_kind: AgentKind,
    /// Configured `default_mode`, if any. Resolve the mode for a new issue
    /// with `ops::default_agent_mode()`, which falls back per agent.
    pub agent_mode: Option<AgentMode>,
    pub default_prompt: Option<String>,
    pub review_prompt: Option<String>,
    pub stack_review_prompt: Option<String>,
    pub orchestrator_prompt: Option<String>,
    /// Shell command run inside a fresh issue worktree before the agent
    /// starts (e.g. dependency install). Prepended to the agent launch
    /// command with `&&`, so the agent only starts if setup succeeds.
    pub setup_script: Option<String>,
    /// Shell command run inside a worktree right before it is removed by
    /// `bork issue archive` (e.g. stopping services, dropping databases).
    pub teardown_script: Option<String>,
    pub done_session_ttl: u64,
    pub debug: bool,
    /// Auto-create issues from PRs the user has been requested to review.
    pub auto_import_reviews: bool,
    /// Auto-create issues from PRs the user has authored.
    pub auto_import_authored_prs: bool,
    /// Allowed agents for this project, if explicitly configured.
    /// `None` means "no restriction; use whatever is installed".
    pub agents_allowlist: Option<Vec<AgentKind>>,
    /// Auto-prompt threshold: prompt the user to prune when on-disk worktree
    /// count meets or exceeds this number.
    pub prune_threshold: u64,
    /// Minimum seconds between auto-prune prompts.
    pub auto_prune_check_interval: u64,
    /// Days a deleted issue stays restorable (`bork issue restore`) before
    /// it is purged. `0` purges on the next sweep.
    pub keep_deleted_days: u64,
    /// Experimental Cursor cloud agents. Off by default; set it in one
    /// project's `.bork/config.toml` to try it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloud_agents: bool,
    /// Per-agent launch overrides. Keyed by `AgentKind`. Use
    /// [`AppConfig::launch_args_for`] to resolve mode-specific args.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub agent_launch: HashMap<AgentKind, AgentLaunchConfig>,
    /// Shell commands from `[hooks]`, run when a card on the focused board
    /// changes (see `event_hooks`). Each event is set or overridden on its
    /// own, so a project can add one hook and keep the global others.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hooks: BTreeMap<HookEvent, String>,
}

/// User-controlled invocation args for a single agent, with optional
/// per-mode overrides.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentLaunchConfig {
    /// Args always passed to this agent regardless of mode.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Per-mode args. When `Some`, these *replace* bork's built-in mode
    /// flags for that mode. An empty `Vec` therefore means "no mode flags".
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub mode_args: HashMap<AgentMode, Vec<String>>,
}

impl AppConfig {
    /// Look up the configured launch override for an agent, if any.
    pub fn agent_launch_for(&self, kind: AgentKind) -> Option<&AgentLaunchConfig> {
        self.agent_launch.get(&kind)
    }

    /// Resolve the configured args for `(agent, mode)`.
    ///
    /// Returns `(base_args, mode_args_override)` where:
    /// - `base_args` is `agent.<name>.args`, always applied.
    /// - `mode_args_override` is `Some(args)` when the user configured
    ///   per-mode args; the caller should use these *instead of* bork's
    ///   built-in mode flags. `None` means "use built-in mode flags".
    pub fn launch_args_for(
        &self,
        kind: AgentKind,
        mode: AgentMode,
    ) -> (&[String], Option<&[String]>) {
        let Some(cfg) = self.agent_launch_for(kind) else {
            return (&[], None);
        };
        let mode_args = cfg.mode_args.get(&mode).map(Vec::as_slice);
        (&cfg.args, mode_args)
    }
}

pub const DEFAULT_DONE_SESSION_TTL: u64 = 300;
pub const DEFAULT_PRUNE_THRESHOLD: u64 = 10;
pub const DEFAULT_AUTO_PRUNE_CHECK_INTERVAL: u64 = 86_400;
pub const DEFAULT_KEEP_DELETED_DAYS: u64 = 30;

pub const DEFAULT_PROMPT_FALLBACK: &str = "The source code is in main/. Use `bork issue start \"Title\" --project <name-or-path> --prompt \"Details...\"` to spin off new issues with their own worktrees and agents.";

pub const DEFAULT_STACK_REVIEW_PROMPT: &str = "Review this PR stack in dependency order. Read all members for context, focusing your review on the PRs where your review is requested. Check each PR against its own base, and check for bugs introduced by interactions between stack members. Report actionable findings against the relevant PR, with severity and file/line references. Do not submit reviews or modify code unless explicitly asked.";

pub const DEFAULT_REVIEW_PROMPT: &str = "Read the diff, check for correctness, regressions, missing tests, and edge cases. Summarize your findings. Use any code review skills that might be installed. Categorize call outs in High, Medium, Low importance. Add file name, linenumber to each call out.";

pub const DEFAULT_ORCHESTRATOR_PROMPT: &str = "You are an orchestrator agent: you coordinate work across multiple bork issues instead of writing code yourself. \
Maintain a planning file (path given below) that holds the overarching goal, a task breakdown, and a status log; keep it updated as work progresses. \
Break the goal into discrete issues and spawn each one with `bork issue start \"Title\" --project <name-or-path> --prompt \"Details...\"`, giving every issue a rich, self-contained prompt. \
Issues you spawn are automatically linked back to you (pass `--link <your-issue-id>` explicitly if a spawned issue ends up unlinked), so you can review just your sub-issues with `bork issue list --linked <your-issue-id> --json`. \
Monitor progress with `bork issue list --json` and `bork issue show <id> --json`. \
Inspect a running agent's output with `tmux capture-pane -p -t <project>-<issue-id>`, and if an agent is heading in the wrong direction, nudge it with `tmux send-keys -t <project>-<issue-id> 'your message' Enter`. \
Do not create a worktree for yourself; the issues you spawn get their own worktrees.";

impl Default for AppConfig {
    fn default() -> Self {
        let project_root = find_project_root();
        Self {
            project_name: default_project_name(&project_root),
            project_root,
            agent_kind: AgentKind::OpenCode,
            agent_mode: None,
            default_prompt: None,
            review_prompt: None,
            stack_review_prompt: None,
            orchestrator_prompt: None,
            setup_script: None,
            teardown_script: None,
            done_session_ttl: DEFAULT_DONE_SESSION_TTL,
            debug: false,
            auto_import_reviews: true,
            auto_import_authored_prs: true,
            agents_allowlist: None,
            prune_threshold: DEFAULT_PRUNE_THRESHOLD,
            auto_prune_check_interval: DEFAULT_AUTO_PRUNE_CHECK_INTERVAL,
            keep_deleted_days: DEFAULT_KEEP_DELETED_DAYS,
            cloud_agents: false,
            agent_launch: HashMap::new(),
            hooks: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppState {
    pub issues: Vec<Issue>,
    /// Unix timestamp of the last completed prune. `None` if never pruned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prune_at: Option<u64>,
    /// Deleted issues that can still be restored, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_issues: Vec<DeletedIssue>,
}

/// Walk up from cwd looking for a `.bork/` directory.
/// This identifies the project container root.
/// Falls back to cwd if not found.
pub fn find_project_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut dir = cwd.as_path();

    loop {
        if dir.join(".bork").is_dir() {
            return dir.to_path_buf();
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }

    cwd
}

fn config_dir(project_root: &Path) -> PathBuf {
    project_root.join(".bork")
}

pub fn agent_status_dir(project_root: &Path) -> PathBuf {
    config_dir(project_root).join("agent-status")
}

pub fn ensure_agent_status_dir(project_root: &Path) {
    let dir = agent_status_dir(project_root);
    if let Err(err) = fs::create_dir_all(&dir) {
        eprintln!("bork: warning: could not create {}: {err}", dir.display());
    }
}

fn state_path(project_root: &Path) -> PathBuf {
    config_dir(project_root).join("state.json")
}

pub(crate) fn error_log_path(project_root: &Path) -> PathBuf {
    config_dir(project_root).join("errors.log")
}

/// Append timestamped lines to `.bork/errors.log` so failures that only
/// flash by in the status bar can be looked at later. Best effort: a failed
/// write is ignored rather than turning one error into two.
pub fn append_error_log(project_root: &Path, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(error_log_path(project_root))
    else {
        return;
    };
    let now = crate::app::unix_now();
    for line in lines {
        let _ = writeln!(file, "[{now}] {line}");
    }
}

pub(crate) fn config_path(project_root: &Path) -> PathBuf {
    config_dir(project_root).join("config.toml")
}

pub fn global_config_path() -> PathBuf {
    global_config_dir().join("config.toml")
}

/// `multiplexer` from the global config file: `"tmux"` (the default),
/// `"rex"` or `"auto"`. Machine-wide only, since it depends on the terminal
/// app, not the project.
pub fn multiplexer_setting() -> Option<String> {
    let contents = fs::read_to_string(global_config_path()).ok()?;
    multiplexer_from(&contents)
}

fn multiplexer_from(contents: &str) -> Option<String> {
    let table = toml_lite::parse(contents);
    Some(table.get("multiplexer")?.as_str()?.trim().to_string())
}

/// Path of the legacy `agents.toml` file. Kept only so we can warn the user
/// once on startup; the file is no longer parsed.
pub fn legacy_agents_config_path() -> PathBuf {
    global_config_dir().join("agents.toml")
}

/// A partial config, where every field is optional. Used as the layer type
/// for the global file and the project file before merging.
#[derive(Debug, Clone, Default)]
pub struct PartialConfig {
    pub project_name: Option<String>,
    pub agent_kind: Option<AgentKind>,
    pub agent_mode: Option<AgentMode>,
    pub default_prompt: Option<String>,
    pub review_prompt: Option<String>,
    pub stack_review_prompt: Option<String>,
    pub orchestrator_prompt: Option<String>,
    pub setup_script: Option<String>,
    pub teardown_script: Option<String>,
    pub done_session_ttl: Option<u64>,
    pub debug: Option<bool>,
    pub auto_import_reviews: Option<bool>,
    pub auto_import_authored_prs: Option<bool>,
    pub agents_allowlist: Option<Vec<AgentKind>>,
    pub prune_threshold: Option<u64>,
    pub auto_prune_check_interval: Option<u64>,
    pub keep_deleted_days: Option<u64>,
    pub cloud_agents: Option<bool>,
    /// Per-agent launch overrides parsed from `[agent.<name>]` sections.
    pub agent_launch: HashMap<AgentKind, PartialAgentLaunch>,
    /// Commands parsed from the `[hooks]` section.
    pub hooks: BTreeMap<HookEvent, String>,
}

/// Partial layer for a single agent's launch config. `None` fields are
/// inherited from the layer below; `Some` fields override.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartialAgentLaunch {
    pub args: Option<Vec<String>>,
    pub mode_args: HashMap<AgentMode, Vec<String>>,
}

impl PartialAgentLaunch {
    fn merge(self, other: PartialAgentLaunch) -> PartialAgentLaunch {
        let mut mode_args = self.mode_args;
        for (mode, args) in other.mode_args {
            mode_args.insert(mode, args);
        }
        PartialAgentLaunch {
            args: other.args.or(self.args),
            mode_args,
        }
    }

    fn materialize(self) -> AgentLaunchConfig {
        AgentLaunchConfig {
            args: self.args.unwrap_or_default(),
            mode_args: self.mode_args,
        }
    }

    fn is_empty(&self) -> bool {
        self.args.is_none() && self.mode_args.is_empty()
    }
}

impl PartialConfig {
    /// Merge `other` on top of `self`. Any field set in `other` wins.
    fn merge(self, other: PartialConfig) -> PartialConfig {
        let mut agent_launch = self.agent_launch;
        for (kind, layer) in other.agent_launch {
            let merged = agent_launch.remove(&kind).unwrap_or_default().merge(layer);
            agent_launch.insert(kind, merged);
        }
        let mut hooks = self.hooks;
        hooks.extend(other.hooks);
        PartialConfig {
            project_name: other.project_name.or(self.project_name),
            agent_kind: other.agent_kind.or(self.agent_kind),
            agent_mode: other.agent_mode.or(self.agent_mode),
            default_prompt: other.default_prompt.or(self.default_prompt),
            review_prompt: other.review_prompt.or(self.review_prompt),
            stack_review_prompt: other.stack_review_prompt.or(self.stack_review_prompt),
            orchestrator_prompt: other.orchestrator_prompt.or(self.orchestrator_prompt),
            setup_script: other.setup_script.or(self.setup_script),
            teardown_script: other.teardown_script.or(self.teardown_script),
            done_session_ttl: other.done_session_ttl.or(self.done_session_ttl),
            debug: other.debug.or(self.debug),
            auto_import_reviews: other.auto_import_reviews.or(self.auto_import_reviews),
            auto_import_authored_prs: other
                .auto_import_authored_prs
                .or(self.auto_import_authored_prs),
            agents_allowlist: other.agents_allowlist.or(self.agents_allowlist),
            prune_threshold: other.prune_threshold.or(self.prune_threshold),
            auto_prune_check_interval: other
                .auto_prune_check_interval
                .or(self.auto_prune_check_interval),
            keep_deleted_days: other.keep_deleted_days.or(self.keep_deleted_days),
            cloud_agents: other.cloud_agents.or(self.cloud_agents),
            agent_launch,
            hooks,
        }
    }
}

pub fn load_config() -> AppConfig {
    let project_root = find_project_root();
    load_config_from(&project_root)
}

/// Load and merge global + project config layers, then materialize an
/// `AppConfig`. Missing files are treated as empty layers.
pub fn load_config_from(project_root: &Path) -> AppConfig {
    let merged =
        read_partial(&global_config_path()).merge(read_partial(&config_path(project_root)));
    materialize(merged, project_root)
}

/// Resolve a merged `PartialConfig` into a concrete `AppConfig`, applying
/// built-in defaults for any field still unset.
fn materialize(merged: PartialConfig, project_root: &Path) -> AppConfig {
    let project_name = merged
        .project_name
        .unwrap_or_else(|| default_project_name(project_root));

    let agent_launch = merged
        .agent_launch
        .into_iter()
        .filter(|(_, layer)| !layer.is_empty())
        .map(|(kind, layer)| (kind, layer.materialize()))
        .collect();

    AppConfig {
        project_name,
        project_root: project_root.to_path_buf(),
        agent_kind: merged.agent_kind.unwrap_or(AgentKind::OpenCode),
        agent_mode: merged.agent_mode,
        default_prompt: merged.default_prompt,
        review_prompt: merged.review_prompt,
        stack_review_prompt: merged.stack_review_prompt,
        orchestrator_prompt: merged.orchestrator_prompt,
        setup_script: merged.setup_script,
        teardown_script: merged.teardown_script,
        done_session_ttl: merged.done_session_ttl.unwrap_or(DEFAULT_DONE_SESSION_TTL),
        debug: merged.debug.unwrap_or(false),
        auto_import_reviews: merged.auto_import_reviews.unwrap_or(true),
        auto_import_authored_prs: merged.auto_import_authored_prs.unwrap_or(true),
        agents_allowlist: merged.agents_allowlist,
        prune_threshold: merged.prune_threshold.unwrap_or(DEFAULT_PRUNE_THRESHOLD),
        auto_prune_check_interval: merged
            .auto_prune_check_interval
            .unwrap_or(DEFAULT_AUTO_PRUNE_CHECK_INTERVAL),
        keep_deleted_days: merged
            .keep_deleted_days
            .unwrap_or(DEFAULT_KEEP_DELETED_DAYS),
        cloud_agents: merged.cloud_agents.unwrap_or(false),
        agent_launch,
        hooks: merged.hooks,
    }
}

fn default_project_name(project_root: &Path) -> String {
    project_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_string()
}

fn read_partial(path: &Path) -> PartialConfig {
    if !path.exists() {
        return PartialConfig::default();
    }
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) => {
            // An unreadable config silently becoming "no config" would make
            // the user's settings vanish with no explanation.
            eprintln!("bork: warning: could not read {}: {err}", path.display());
            return PartialConfig::default();
        }
    };
    let (table, warnings) = toml_lite::parse_with_warnings(&contents);
    for warning in warnings {
        eprintln!("bork: warning: {}: {warning}", path.display());
    }
    partial_from_table(&table)
}

#[cfg(test)]
pub(crate) fn parse_partial(contents: &str) -> PartialConfig {
    let (table, _) = toml_lite::parse_with_warnings(contents);
    partial_from_table(&table)
}

fn partial_from_table(table: &Table) -> PartialConfig {
    let project_name = table
        .get("project_name")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    // Accept both `agent_kind` (project-flavoured) and `default_agent`
    // (global-flavoured). They mean the same thing.
    let agent_kind = table
        .get("agent_kind")
        .or_else(|| table.get("default_agent"))
        .and_then(|v| v.as_str())
        .and_then(AgentKind::parse);

    // Accept both `agent_mode` (project-flavoured) and `default_mode`
    // (global-flavoured). They mean the same thing.
    let agent_mode = table
        .get("agent_mode")
        .or_else(|| table.get("default_mode"))
        .and_then(|v| v.as_str())
        .and_then(AgentMode::parse);

    let default_prompt = table
        .get("default_prompt")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let stack_review_prompt = table
        .get("stack_review_prompt")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let review_prompt = table
        .get("review_prompt")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let orchestrator_prompt = table
        .get("orchestrator_prompt")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let setup_script = table
        .get("setup_script")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let teardown_script = table
        .get("teardown_script")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let done_session_ttl = table.get("done_session_ttl").and_then(|v| v.as_u64());
    let debug = table.get("debug").and_then(|v| v.as_bool());
    let auto_import_reviews = table.get("auto_import_reviews").and_then(|v| v.as_bool());
    let auto_import_authored_prs = table
        .get("auto_import_authored_prs")
        .and_then(|v| v.as_bool());

    let agents_allowlist = table.get("agents").and_then(|v| v.as_list()).map(|items| {
        items
            .iter()
            .filter_map(|s| AgentKind::parse(s.as_str()))
            .collect::<Vec<_>>()
    });

    let prune_threshold = table.get("prune_threshold").and_then(|v| v.as_u64());
    let auto_prune_check_interval = table
        .get("auto_prune_check_interval")
        .and_then(|v| v.as_u64());
    let keep_deleted_days = table.get("keep_deleted_days").and_then(|v| v.as_u64());
    let cloud_agents = table.get("cloud_agents").and_then(|v| v.as_bool());
    let agent_launch = collect_agent_launch(table);

    PartialConfig {
        project_name,
        agent_kind,
        agent_mode,
        default_prompt,
        review_prompt,
        stack_review_prompt,
        orchestrator_prompt,
        setup_script,
        teardown_script,
        done_session_ttl,
        debug,
        auto_import_reviews,
        auto_import_authored_prs,
        agents_allowlist,
        prune_threshold,
        auto_prune_check_interval,
        keep_deleted_days,
        cloud_agents,
        agent_launch,
        hooks: collect_hooks(table),
    }
}

/// Read `hooks.<event>` keys. An empty command is kept, so a project can
/// turn off a hook set in the global file; it is never run.
fn collect_hooks(table: &Table) -> BTreeMap<HookEvent, String> {
    table
        .iter()
        .filter_map(|(key, value)| {
            let event = HookEvent::parse(key.strip_prefix("hooks.")?)?;
            Some((event, value.as_str()?.to_string()))
        })
        .collect()
}

/// Scan dotted keys of the form `agent.<name>.args` and
/// `agent.<name>.mode.<mode>.args` and bucket them per agent.
fn collect_agent_launch(table: &Table) -> HashMap<AgentKind, PartialAgentLaunch> {
    let mut out: HashMap<AgentKind, PartialAgentLaunch> = HashMap::new();
    for (key, value) in table {
        let Some(rest) = key.strip_prefix("agent.") else {
            continue;
        };
        let mut parts = rest.split('.');
        let Some(agent_name) = parts.next() else {
            continue;
        };
        let Some(kind) = AgentKind::parse(agent_name) else {
            continue;
        };
        let Some(items) = value.as_list() else {
            continue;
        };
        let args: Vec<String> = items.to_vec();

        let entry = out.entry(kind).or_default();
        match (parts.next(), parts.next(), parts.next()) {
            (Some("args"), None, None) => {
                entry.args = Some(args);
            }
            (Some("mode"), Some(mode_name), Some("args")) if parts.next().is_none() => {
                if let Some(mode) = AgentMode::parse(mode_name) {
                    entry.mode_args.insert(mode, args);
                }
            }
            _ => {}
        }
    }
    out
}

pub fn load_state(project_root: &Path) -> AppState {
    try_load_state(project_root).unwrap_or_default()
}

/// Load state, distinguishing "no file yet" (`Some(default)`) from "file
/// exists but is unreadable or corrupt" (`None`). Callers that merge external
/// changes must skip the merge on `None`, otherwise a transient parse failure
/// would wipe the in-memory board. Reads never modify the file; corrupt
/// content is preserved by [`save_state`] right before it would be clobbered.
pub fn try_load_state(project_root: &Path) -> Option<AppState> {
    let path = state_path(project_root);
    if !path.exists() {
        return Some(AppState::default());
    }
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) => {
            eprintln!("bork: warning: could not read {}: {err}", path.display());
            return None;
        }
    };
    let mut state = match serde_json::from_str::<AppState>(&contents) {
        Ok(state) => state,
        Err(err) => {
            eprintln!("bork: warning: {} is corrupt: {err}", path.display());
            // Flag the file so the next save backs it up before clobbering it.
            flag_corrupt_state(&path);
            return None;
        }
    };
    let mut legacy_stores = crate::external::agent::LegacySessionStores::new(project_root);
    let deleted = state
        .deleted_issues
        .iter_mut()
        .map(|entry| &mut entry.issue);
    for issue in state.issues.iter_mut().chain(deleted) {
        if let Some(sid) = issue.migrate_legacy_fields() {
            if let Some(owner) = legacy_stores.attribute(&sid, issue.agent_kind) {
                issue.sessions.entry(owner).or_insert(sid);
            }
        }
    }
    Some(state)
}

pub fn state_mtime(project_root: &Path) -> Option<SystemTime> {
    fs::metadata(state_path(project_root)).ok()?.modified().ok()
}

/// Paths that `try_load_state` found corrupt on disk. `save_state` consumes
/// (and clears) an entry to decide whether to back the file up before it
/// clobbers it, so we only pay for the corrupt-file reread when a load
/// actually flagged the file. Keyed by the resolved `state.json` path.
static CORRUPT_STATE_PATHS: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

fn flag_corrupt_state(path: &Path) {
    let mut guard = CORRUPT_STATE_PATHS.lock().unwrap();
    guard
        .get_or_insert_with(HashSet::new)
        .insert(path.to_path_buf());
}

/// Returns whether `path` was flagged corrupt by a prior load, clearing the
/// flag so a subsequent save won't redundantly back the file up.
fn take_corrupt_flag(path: &Path) -> bool {
    let mut guard = CORRUPT_STATE_PATHS.lock().unwrap();
    guard.as_mut().is_some_and(|set| set.remove(path))
}

/// Atomically write `bytes` to `path`: write to a per-process temp sibling,
/// `fsync` it, then `rename` over the destination. The fsync is the durability
/// guarantee the design relies on: without it a crash or power loss could leave
/// a truncated file behind the journaled rename. The temp file is cleaned up on
/// any failure. Each write gets its own temp, `<stem>.tmp.<pid>-<seq>`, which is
/// the name `sweep_stale_tmp_files` reclaims and backups skip.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    // The TUI saves from its main loop and from background threads, so the
    // pid alone would give two concurrent writers the same temp file.
    static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}-{seq}", std::process::id()));
    let result = (|| -> anyhow::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Run `f` while holding an exclusive lock on the project's state file, so
/// concurrent bork processes serialize their load-modify-save sequences.
/// The lock is a blocking `flock` on `.bork/state.lock`; the OS releases it
/// when the file closes, including if the process dies mid-operation.
///
/// Must not nest: `flock` locks per open file, so calling this again from
/// inside `f` opens a second file and blocks forever on the first lock.
pub fn with_state_lock<T>(
    project_root: &Path,
    f: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let dir = config_dir(project_root);
    fs::create_dir_all(&dir)?;

    let _lock = lock_exclusive(&dir.join("state.lock"))?;
    f()
}

/// Open (creating if needed) `path` and take a blocking exclusive `flock` on
/// it. The lock is held until the returned file is dropped.
pub fn lock_exclusive(path: &Path) -> std::io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    // SAFETY: the fd is a valid descriptor owned by `file` for the call's duration.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

pub fn save_state(state: &AppState, project_root: &Path) -> anyhow::Result<()> {
    let dir = config_dir(project_root);
    fs::create_dir_all(&dir)?;

    let path = state_path(project_root);
    let json = serde_json::to_string_pretty(state)?;

    // Only reread the on-disk file when a prior load flagged it corrupt. This
    // rename is the moment that corrupt content would be lost forever, so
    // preserve a copy for recovery first. Re-checking here (rather than trusting
    // the flag blindly) guards against a concurrent writer having already fixed
    // the file since the load.
    if take_corrupt_flag(&path) {
        if let Ok(existing) = fs::read_to_string(&path) {
            if serde_json::from_str::<AppState>(&existing).is_err() {
                let backup = path.with_extension("json.corrupt");
                let _ = fs::copy(&path, &backup);
                eprintln!(
                    "bork: warning: overwriting corrupt {}; original preserved at {}",
                    path.display(),
                    backup.display()
                );
            }
        }
    }

    atomic_write(&path, json.as_bytes())
}

/// Remove leftover `*.tmp.<pid>-<seq>` files (and the `*.tmp.<pid>` ones older
/// versions wrote) from any [`atomic_write`] caller that
/// crashed before the atomic rename (e.g. `state.tmp.*`, `config.tmp.*`,
/// `projects.tmp.*`). Called once per project at TUI startup.
pub fn sweep_stale_tmp_files(project_root: &Path) {
    let dir = config_dir(project_root);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        // `atomic_write` names temps `<stem>.tmp.<pid>-<seq>`, so match the
        // shared suffix across all writers rather than just state.
        if !is_stale_tmp_name(name) {
            continue;
        }
        // Leave fresh tmp files alone: another process may be mid-write.
        let is_stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
            .is_some_and(|age| age.as_secs() > 60);
        if is_stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// True if `name` looks like an [`atomic_write`] temp file: a `.tmp.<pid>-<seq>`
/// suffix, or the `.tmp.<pid>` that older versions wrote, with all-digit parts.
pub(crate) fn is_stale_tmp_name(name: &str) -> bool {
    let Some(suffix) = name.rsplit_once(".tmp.").map(|(_, rest)| rest) else {
        return false;
    };
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    match suffix.split_once('-') {
        Some((pid, seq)) => is_number(pid) && is_number(seq),
        None => is_number(suffix),
    }
}

/// Modification time of a project's `.bork/config.toml`, if it exists.
/// Used by the TUI to pick up `bork config set` edits without a restart.
pub fn config_mtime(project_root: &Path) -> Option<SystemTime> {
    fs::metadata(config_path(project_root))
        .ok()?
        .modified()
        .ok()
}

/// Set a single top-level scalar `key = value` in a config file, in place.
///
/// If the key already exists at the top level it is replaced; otherwise it is
/// inserted before the first `[section]` header (or appended if there is none).
/// Comments and unknown lines are preserved. `global` selects the global config
/// file (`~/.config/bork/config.toml`) instead of the project file.
pub fn set_config_value(
    project_root: &Path,
    global: bool,
    key: &str,
    value: &str,
) -> anyhow::Result<PathBuf> {
    let path = if global {
        global_config_path()
    } else {
        config_path(project_root)
    };

    let existing = fs::read_to_string(&path).unwrap_or_default();
    let new_line = format!("{} = {}", key, value);
    let updated = upsert_toml_line(&existing, key, &new_line);

    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    atomic_write(&path, updated.as_bytes())?;

    Ok(path)
}

/// Replace an existing top-level `key = ...` line with `new_line`, or insert it
/// before the first section header. Only top-level (pre-first-section) keys are
/// matched so we never accidentally edit a key inside a `[section]`.
fn upsert_toml_line(contents: &str, key: &str, new_line: &str) -> String {
    let mut lines: Vec<String> = contents.lines().map(str::to_string).collect();
    let mut insert_at = lines.len();
    let mut found = false;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            // Top-level keys can only appear before the first section.
            insert_at = i;
            break;
        }
        if line_key(trimmed) == Some(key) {
            found = true;
            insert_at = i;
            break;
        }
    }

    if found {
        lines[insert_at] = new_line.to_string();
    } else {
        lines.insert(insert_at, new_line.to_string());
    }

    let mut out = lines.join("\n");
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Extract the bare key from a `key = value` line, ignoring comments and blanks.
fn line_key(trimmed: &str) -> Option<&str> {
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (k, _) = trimmed.split_once('=')?;
    Some(k.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiplexer_setting_reads_the_top_level_key() {
        assert_eq!(
            multiplexer_from("multiplexer = \"auto\"\n").as_deref(),
            Some("auto")
        );
        assert_eq!(multiplexer_from("debug = true\n"), None);
    }

    fn merge_to_app(global: &str, project: &str) -> AppConfig {
        let merged = parse_partial(global).merge(parse_partial(project));
        materialize(merged, Path::new("."))
    }

    #[test]
    fn parse_partial_with_done_session_ttl() {
        let p = parse_partial(
            r#"
project_name = "myproject"
agent_kind = "opencode"
done_session_ttl = "600"
"#,
        );
        assert_eq!(p.done_session_ttl, Some(600));
    }

    #[test]
    fn parse_partial_without_done_session_ttl() {
        let p = parse_partial(
            r#"
project_name = "myproject"
agent_kind = "opencode"
"#,
        );
        assert_eq!(p.done_session_ttl, None);
    }

    #[test]
    fn parse_partial_basic_fields() {
        let p = parse_partial(
            r#"
project_name = "bork"
agent_kind = "claude"
default_prompt = "Do the thing"
review_prompt = "Review the thing"
"#,
        );
        assert_eq!(p.project_name.as_deref(), Some("bork"));
        assert_eq!(p.agent_kind, Some(AgentKind::Claude));
        assert_eq!(p.default_prompt.as_deref(), Some("Do the thing"));
        assert_eq!(p.review_prompt.as_deref(), Some("Review the thing"));
    }

    #[test]
    fn stack_review_prompt_has_independent_global_and_project_precedence() {
        let global = r#"review_prompt = "single"
stack_review_prompt = "global stack""#;
        assert_eq!(
            merge_to_app(global, "").stack_review_prompt.as_deref(),
            Some("global stack")
        );
        let config = merge_to_app(global, r#"stack_review_prompt = "project stack""#);
        assert_eq!(config.stack_review_prompt.as_deref(), Some("project stack"));
        assert_eq!(config.review_prompt.as_deref(), Some("single"));
        assert!(merge_to_app("", "").stack_review_prompt.is_none());
    }

    #[test]
    fn parse_partial_review_prompt() {
        let p = parse_partial(r#"review_prompt = "Look closely""#);
        assert_eq!(p.review_prompt.as_deref(), Some("Look closely"));
    }

    #[test]
    fn merge_project_review_prompt_overrides_global() {
        let cfg = merge_to_app(
            r#"review_prompt = "from global""#,
            r#"review_prompt = "from project""#,
        );
        assert_eq!(cfg.review_prompt.as_deref(), Some("from project"));
    }

    #[test]
    fn merge_global_review_prompt_used_when_project_unset() {
        let cfg = merge_to_app(r#"review_prompt = "from global""#, "");
        assert_eq!(cfg.review_prompt.as_deref(), Some("from global"));
    }

    #[test]
    fn merge_empty_layers_leave_review_prompt_unset() {
        let cfg = merge_to_app("", "");
        assert!(cfg.review_prompt.is_none());
    }

    #[test]
    fn parse_partial_orchestrator_prompt() {
        let p = parse_partial(r#"orchestrator_prompt = "Coordinate the swarm""#);
        assert_eq!(
            p.orchestrator_prompt.as_deref(),
            Some("Coordinate the swarm")
        );
    }

    #[test]
    fn merge_project_orchestrator_prompt_overrides_global() {
        let cfg = merge_to_app(
            r#"orchestrator_prompt = "from global""#,
            r#"orchestrator_prompt = "from project""#,
        );
        assert_eq!(cfg.orchestrator_prompt.as_deref(), Some("from project"));
    }

    #[test]
    fn merge_global_orchestrator_prompt_used_when_project_unset() {
        let cfg = merge_to_app(r#"orchestrator_prompt = "from global""#, "");
        assert_eq!(cfg.orchestrator_prompt.as_deref(), Some("from global"));
    }

    #[test]
    fn merge_empty_layers_leave_orchestrator_prompt_unset() {
        let cfg = merge_to_app("", "");
        assert!(cfg.orchestrator_prompt.is_none());
    }

    #[test]
    fn parse_partial_setup_and_teardown_scripts() {
        let p = parse_partial(
            r#"
setup_script = "npm install && cp .env.example .env"
teardown_script = "docker compose down"
"#,
        );
        assert_eq!(
            p.setup_script.as_deref(),
            Some("npm install && cp .env.example .env")
        );
        assert_eq!(p.teardown_script.as_deref(), Some("docker compose down"));
    }

    #[test]
    fn merge_project_setup_script_overrides_global() {
        let cfg = merge_to_app(
            r#"setup_script = "global-setup""#,
            r#"setup_script = "project-setup""#,
        );
        assert_eq!(cfg.setup_script.as_deref(), Some("project-setup"));
    }

    #[test]
    fn merge_global_setup_script_used_when_project_unset() {
        let cfg = merge_to_app(r#"setup_script = "global-setup""#, "");
        assert_eq!(cfg.setup_script.as_deref(), Some("global-setup"));
    }

    #[test]
    fn merge_empty_layers_leave_scripts_unset() {
        let cfg = merge_to_app("", "");
        assert!(cfg.setup_script.is_none());
        assert!(cfg.teardown_script.is_none());
    }

    #[test]
    fn merge_hooks_per_event_so_a_project_overrides_or_clears_one() {
        let cfg = merge_to_app(
            "[hooks]\npr_merged = \"global-merged\"\ncard_moved = \"global-moved\"\nchecks_failed = \"global-failed\"\nnot_an_event = \"x\"\n",
            "[hooks]\npr_merged = \"project-merged\"\ncard_moved = \"\"\n",
        );
        let hooks: Vec<(&str, &str)> = cfg
            .hooks
            .iter()
            .map(|(event, command)| (event.name(), command.as_str()))
            .collect();
        assert_eq!(
            hooks,
            vec![
                ("pr_merged", "project-merged"),
                ("checks_failed", "global-failed"),
                ("card_moved", ""),
            ]
        );
    }

    #[test]
    fn parse_partial_default_agent_alias() {
        let p = parse_partial(r#"default_agent = "claude""#);
        assert_eq!(p.agent_kind, Some(AgentKind::Claude));
    }

    #[test]
    fn parse_partial_agent_mode() {
        let p = parse_partial(r#"agent_mode = "yolo""#);
        assert_eq!(p.agent_mode, Some(AgentMode::Yolo));
    }

    #[test]
    fn parse_partial_default_mode_alias() {
        let p = parse_partial(r#"default_mode = "build""#);
        assert_eq!(p.agent_mode, Some(AgentMode::Build));
    }

    #[test]
    fn agent_mode_is_unset_without_default_mode() {
        let cfg = merge_to_app("", "");
        assert_eq!(cfg.agent_mode, None);
    }

    #[test]
    fn merge_project_agent_mode_overrides_global() {
        let cfg = merge_to_app(r#"default_mode = "plan""#, r#"agent_mode = "yolo""#);
        assert_eq!(cfg.agent_mode, Some(AgentMode::Yolo));
    }

    #[test]
    fn merge_global_agent_mode_used_when_project_unset() {
        let cfg = merge_to_app(r#"default_mode = "build""#, "");
        assert_eq!(cfg.agent_mode, Some(AgentMode::Build));
    }

    #[test]
    fn parse_partial_codex_agent_kind() {
        let p = parse_partial(r#"agent_kind = "codex""#);
        assert_eq!(p.agent_kind, Some(AgentKind::Codex));
    }

    #[test]
    fn parse_partial_empty_yields_no_values() {
        let p = parse_partial("");
        assert!(p.project_name.is_none());
        assert!(p.agent_kind.is_none());
        assert!(p.default_prompt.is_none());
        assert!(p.review_prompt.is_none());
        assert!(p.setup_script.is_none());
        assert!(p.teardown_script.is_none());
        assert!(p.done_session_ttl.is_none());
        assert!(p.debug.is_none());
        assert!(p.agents_allowlist.is_none());
    }

    #[test]
    fn parse_partial_ignores_comments_and_blanks() {
        let p = parse_partial(
            r#"
# This is a comment
project_name = "test"

# Another comment
agent_kind = "opencode"
"#,
        );
        assert_eq!(p.project_name.as_deref(), Some("test"));
    }

    #[test]
    fn parse_partial_invalid_ttl_is_none() {
        let p = parse_partial(r#"done_session_ttl = "notanumber""#);
        assert_eq!(p.done_session_ttl, None);
    }

    #[test]
    fn parse_partial_debug_true() {
        let p = parse_partial("debug = true");
        assert_eq!(p.debug, Some(true));
    }

    #[test]
    fn parse_partial_debug_quoted_true() {
        let p = parse_partial(r#"debug = "true""#);
        assert_eq!(p.debug, Some(true));
    }

    #[test]
    fn parse_partial_auto_import_flags() {
        let p = parse_partial(
            r#"
auto_import_reviews = false
auto_import_authored_prs = true
"#,
        );
        assert_eq!(p.auto_import_reviews, Some(false));
        assert_eq!(p.auto_import_authored_prs, Some(true));
    }

    #[test]
    fn auto_import_flags_default_to_true() {
        let cfg = merge_to_app("", "");
        assert!(cfg.auto_import_reviews);
        assert!(cfg.auto_import_authored_prs);
    }

    #[test]
    fn auto_import_reviews_project_overrides_global() {
        let cfg = merge_to_app(
            r#"auto_import_reviews = true"#,
            r#"auto_import_reviews = false"#,
        );
        assert!(!cfg.auto_import_reviews);
        // The unset flag still defaults on.
        assert!(cfg.auto_import_authored_prs);
    }

    #[test]
    fn upsert_replaces_existing_top_level_key() {
        let out = upsert_toml_line(
            "project_name = \"bork\"\nauto_import_reviews = true\n",
            "auto_import_reviews",
            "auto_import_reviews = false",
        );
        assert_eq!(
            out,
            "project_name = \"bork\"\nauto_import_reviews = false\n"
        );
    }

    #[test]
    fn upsert_inserts_before_first_section() {
        let out = upsert_toml_line(
            "project_name = \"bork\"\n\n[agent.claude]\nargs = [\"--foo\"]\n",
            "auto_import_reviews",
            "auto_import_reviews = false",
        );
        assert_eq!(
            out,
            "project_name = \"bork\"\n\nauto_import_reviews = false\n[agent.claude]\nargs = [\"--foo\"]\n"
        );
    }

    #[test]
    fn upsert_appends_when_key_absent_and_no_section() {
        let out = upsert_toml_line("project_name = \"bork\"\n", "debug", "debug = true");
        assert_eq!(out, "project_name = \"bork\"\ndebug = true\n");
    }

    #[test]
    fn upsert_does_not_touch_same_key_inside_section() {
        // A key named like ours but nested in a section must not be matched.
        let out = upsert_toml_line(
            "project_name = \"bork\"\n[agent.claude]\ndebug = false\n",
            "debug",
            "debug = true",
        );
        assert_eq!(
            out,
            "project_name = \"bork\"\ndebug = true\n[agent.claude]\ndebug = false\n"
        );
    }

    #[test]
    fn upsert_preserves_comments() {
        let out = upsert_toml_line(
            "# top comment\nproject_name = \"bork\"\n",
            "auto_import_reviews",
            "auto_import_reviews = false",
        );
        assert_eq!(
            out,
            "# top comment\nproject_name = \"bork\"\nauto_import_reviews = false\n"
        );
    }

    #[test]
    fn parse_partial_agents_allowlist_array() {
        let p = parse_partial(r#"agents = ["claude", "opencode"]"#);
        assert_eq!(
            p.agents_allowlist,
            Some(vec![AgentKind::Claude, AgentKind::OpenCode])
        );
    }

    #[test]
    fn parse_partial_agents_allowlist_skips_unknown() {
        let p = parse_partial(r#"agents = ["claude", "bogus", "opencode"]"#);
        assert_eq!(
            p.agents_allowlist,
            Some(vec![AgentKind::Claude, AgentKind::OpenCode])
        );
    }

    #[test]
    fn merge_project_overrides_global() {
        let cfg = merge_to_app(
            r#"
default_agent = "claude"
done_session_ttl = 600
"#,
            r#"
project_name = "bork"
agent_kind = "opencode"
"#,
        );
        assert_eq!(cfg.project_name, "bork");
        assert_eq!(cfg.agent_kind, AgentKind::OpenCode);
        assert_eq!(cfg.done_session_ttl, 600);
    }

    #[test]
    fn merge_global_provides_defaults() {
        let cfg = merge_to_app(
            r#"
default_agent = "claude"
done_session_ttl = 900
debug = true
"#,
            r#"project_name = "bork""#,
        );
        assert_eq!(cfg.agent_kind, AgentKind::Claude);
        assert_eq!(cfg.done_session_ttl, 900);
        assert!(cfg.debug);
    }

    #[test]
    fn merge_project_agents_overrides_global_agents() {
        let cfg = merge_to_app(
            r#"agents = ["claude", "opencode", "codex"]"#,
            r#"agents = ["opencode"]"#,
        );
        assert_eq!(cfg.agents_allowlist, Some(vec![AgentKind::OpenCode]));
    }

    #[test]
    fn merge_empty_layers_uses_builtins() {
        let cfg = merge_to_app("", "");
        assert_eq!(cfg.agent_kind, AgentKind::OpenCode);
        assert_eq!(cfg.done_session_ttl, DEFAULT_DONE_SESSION_TTL);
        assert!(!cfg.debug);
        assert!(cfg.agents_allowlist.is_none());
        assert_eq!(cfg.prune_threshold, DEFAULT_PRUNE_THRESHOLD);
        assert_eq!(
            cfg.auto_prune_check_interval,
            DEFAULT_AUTO_PRUNE_CHECK_INTERVAL
        );
        assert!(cfg.agent_launch.is_empty());
    }

    #[test]
    fn parse_partial_prune_keys() {
        let p = parse_partial(
            r#"
prune_threshold = 15
auto_prune_check_interval = 3600
"#,
        );
        assert_eq!(p.prune_threshold, Some(15));
        assert_eq!(p.auto_prune_check_interval, Some(3600));
    }

    #[test]
    fn keep_deleted_days_defaults_to_30_and_project_overrides_global() {
        assert_eq!(merge_to_app("", "").keep_deleted_days, 30);
        let cfg = merge_to_app("keep_deleted_days = 7", "keep_deleted_days = 0");
        assert_eq!(cfg.keep_deleted_days, 0);
        assert_eq!(
            merge_to_app("keep_deleted_days = 7", "").keep_deleted_days,
            7
        );
    }

    #[test]
    fn state_roundtrips_deleted_issues_and_loads_without_them() {
        let state = AppState {
            issues: Vec::new(),
            last_prune_at: None,
            deleted_issues: vec![DeletedIssue {
                issue: Issue::new(
                    "bork-1",
                    "Gone",
                    crate::types::Column::Todo,
                    AgentKind::Claude,
                ),
                deleted_at: 1_700_000_000,
            }],
        };
        let json = serde_json::to_string(&state).unwrap();
        let back: AppState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.deleted_issues, state.deleted_issues);

        let old: AppState = serde_json::from_str(r#"{"issues":[]}"#).unwrap();
        assert!(old.deleted_issues.is_empty());
        let empty = serde_json::to_string(&old).unwrap();
        assert!(!empty.contains("deleted_issues"));
    }

    #[test]
    fn state_roundtrips_last_prune_at() {
        let state = AppState {
            issues: Vec::new(),
            last_prune_at: Some(1_700_000_000),
            deleted_issues: Vec::new(),
        };
        let json = serde_json::to_string(&state).unwrap();
        let roundtrip: AppState = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip.last_prune_at, Some(1_700_000_000));
    }

    #[test]
    fn state_without_last_prune_at_defaults_to_none() {
        let state: AppState = serde_json::from_str(r#"{"issues":[]}"#).unwrap();
        assert_eq!(state.last_prune_at, None);
    }

    #[test]
    fn state_omits_last_prune_at_when_none() {
        let state = AppState::default();
        let json = serde_json::to_string(&state).unwrap();
        assert!(!json.contains("last_prune_at"));
    }

    // --- agent_launch parsing ---

    #[test]
    fn parse_partial_agent_base_args_from_section() {
        let p = parse_partial(
            r#"
[agent.claude]
args = ["--dangerously-skip-permissions"]
"#,
        );
        let claude = p.agent_launch.get(&AgentKind::Claude).unwrap();
        assert_eq!(
            claude.args.as_deref(),
            Some(&["--dangerously-skip-permissions".to_string()][..])
        );
        assert!(claude.mode_args.is_empty());
    }

    #[test]
    fn parse_partial_agent_mode_args_replace_builtins() {
        let p = parse_partial(
            r#"
[agent.claude.mode.build]
args = ["--dangerously-skip-permissions"]
"#,
        );
        let claude = p.agent_launch.get(&AgentKind::Claude).unwrap();
        assert!(claude.args.is_none());
        assert_eq!(
            claude.mode_args.get(&AgentMode::Build).map(Vec::as_slice),
            Some(&["--dangerously-skip-permissions".to_string()][..])
        );
    }

    #[test]
    fn parse_partial_supports_dotted_keys() {
        let p = parse_partial(r#"agent.codex.mode.yolo.args = ["--bypass"]"#);
        let codex = p.agent_launch.get(&AgentKind::Codex).unwrap();
        assert_eq!(
            codex.mode_args.get(&AgentMode::Yolo).map(Vec::as_slice),
            Some(&["--bypass".to_string()][..])
        );
    }

    #[test]
    fn parse_partial_ignores_unknown_agent_or_mode() {
        let p = parse_partial(
            r#"
[agent.bogus]
args = ["--x"]
[agent.claude.mode.wat]
args = ["--y"]
"#,
        );
        // Unknown agent dropped entirely.
        assert!(!p.agent_launch.contains_key(&AgentKind::OpenCode));
        // Unknown mode names produce no mode_args entry for Claude.
        let claude = p.agent_launch.get(&AgentKind::Claude);
        assert!(
            claude.is_none_or(|c| c.mode_args.is_empty()),
            "unknown mode names should not register",
        );
    }

    #[test]
    fn merge_project_agent_launch_overrides_global() {
        let cfg = merge_to_app(
            r#"
[agent.claude]
args = ["--from-global"]
"#,
            r#"
[agent.claude]
args = ["--from-project"]
"#,
        );
        let claude = cfg.agent_launch.get(&AgentKind::Claude).unwrap();
        assert_eq!(claude.args, vec!["--from-project".to_string()]);
    }

    #[test]
    fn merge_layers_keep_disjoint_agent_launch_keys() {
        let cfg = merge_to_app(
            r#"
[agent.claude]
args = ["--global-claude"]
"#,
            r#"
[agent.codex]
args = ["--project-codex"]
"#,
        );
        let claude = cfg.agent_launch.get(&AgentKind::Claude).unwrap();
        assert_eq!(claude.args, vec!["--global-claude".to_string()]);
        let codex = cfg.agent_launch.get(&AgentKind::Codex).unwrap();
        assert_eq!(codex.args, vec!["--project-codex".to_string()]);
    }

    #[test]
    fn merge_project_clears_mode_args_with_empty_array() {
        let cfg = merge_to_app(
            r#"
[agent.claude.mode.plan]
args = ["--permission-mode", "plan"]
"#,
            r#"
[agent.claude.mode.plan]
args = []
"#,
        );
        let claude = cfg.agent_launch.get(&AgentKind::Claude).unwrap();
        let plan_args = claude.mode_args.get(&AgentMode::Plan).unwrap();
        assert!(plan_args.is_empty());
    }

    #[test]
    fn launch_args_for_returns_base_and_mode_override() {
        let cfg = merge_to_app(
            "",
            r#"
[agent.claude]
args = ["--extra"]
[agent.claude.mode.build]
args = ["--dangerously-skip-permissions"]
"#,
        );
        let (base, mode_args) = cfg.launch_args_for(AgentKind::Claude, AgentMode::Build);
        assert_eq!(base, &["--extra".to_string()]);
        assert_eq!(
            mode_args,
            Some(&["--dangerously-skip-permissions".to_string()][..])
        );
    }

    #[test]
    fn launch_args_for_returns_none_when_unconfigured() {
        let cfg = merge_to_app("", "");
        let (base, mode_args) = cfg.launch_args_for(AgentKind::Claude, AgentMode::Plan);
        assert!(base.is_empty());
        assert!(mode_args.is_none());
    }

    // --- state persistence ---

    fn temp_project() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".bork")).unwrap();
        dir
    }

    #[test]
    fn load_state_missing_file_returns_default() {
        let dir = temp_project();
        let state = load_state(dir.path());
        assert!(state.issues.is_empty());
    }

    #[test]
    fn save_then_load_state_roundtrips() {
        let dir = temp_project();
        let state = AppState {
            issues: vec![crate::types::Issue::new(
                "bork-1",
                "Test",
                crate::types::Column::Todo,
                AgentKind::OpenCode,
            )],
            last_prune_at: None,
            deleted_issues: Vec::new(),
        };
        save_state(&state, dir.path()).unwrap();
        let loaded = load_state(dir.path());
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].id, "bork-1");
    }

    #[test]
    fn try_load_state_returns_none_for_corrupt_file_without_touching_it() {
        let dir = temp_project();
        let path = dir.path().join(".bork").join("state.json");
        fs::write(&path, "{ this is not json").unwrap();

        // Reads never modify the file (read-only CLI commands and version
        // mismatches must not move a live state.json aside).
        assert!(try_load_state(dir.path()).is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ this is not json");

        // load_state degrades to an empty board.
        assert!(load_state(dir.path()).issues.is_empty());
    }

    #[test]
    fn save_state_backs_up_corrupt_file_before_overwriting() {
        let dir = temp_project();
        let path = dir.path().join(".bork").join("state.json");
        fs::write(&path, "{ this is not json").unwrap();

        // The load path flags the file corrupt; the next save honors that flag
        // and backs the file up before clobbering it.
        assert!(try_load_state(dir.path()).is_none());
        save_state(&AppState::default(), dir.path()).unwrap();

        // New state written, original corrupt content preserved for recovery.
        assert!(load_state(dir.path()).issues.is_empty());
        let backup = path.with_extension("json.corrupt");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "{ this is not json");
    }

    #[test]
    fn save_state_skips_backup_when_load_did_not_flag_corruption() {
        let dir = temp_project();
        let path = dir.path().join(".bork").join("state.json");
        fs::write(&path, "{ this is not json").unwrap();

        // Without a load flagging corruption, save_state does not pay the
        // reread and does not produce a backup (the common, healthy path).
        save_state(&AppState::default(), dir.path()).unwrap();

        assert!(load_state(dir.path()).issues.is_empty());
        let backup = path.with_extension("json.corrupt");
        assert!(!backup.exists());
    }

    #[test]
    fn sweep_removes_only_stale_tmp_files() {
        let dir = temp_project();
        let bork = dir.path().join(".bork");
        // Stale temps from every atomic_write caller must be reclaimed, not
        // just state.tmp.* (config.tmp.* / projects.tmp.* previously leaked).
        let stale_state = bork.join("state.tmp.12345");
        let stale_config = bork.join("config.tmp.12345");
        let stale_projects = bork.join("projects.tmp.12345");
        let fresh = bork.join("state.tmp.67890");
        let unrelated = bork.join("state.json");
        fs::write(&stale_state, "old").unwrap();
        fs::write(&stale_config, "old").unwrap();
        fs::write(&stale_projects, "old").unwrap();
        fs::write(&fresh, "new").unwrap();
        fs::write(&unrelated, "{}").unwrap();

        // Backdate the stale files beyond the 60s threshold.
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
        for stale in [&stale_state, &stale_config, &stale_projects] {
            let file = fs::File::options().write(true).open(stale).unwrap();
            file.set_modified(old_time).unwrap();
        }

        sweep_stale_tmp_files(dir.path());

        assert!(!stale_state.exists(), "stale state tmp should be removed");
        assert!(!stale_config.exists(), "stale config tmp should be removed");
        assert!(
            !stale_projects.exists(),
            "stale projects tmp should be removed"
        );
        assert!(fresh.exists(), "fresh tmp file must be left alone");
        assert!(unrelated.exists());
    }

    #[test]
    fn is_stale_tmp_name_matches_only_pid_suffixed_temps() {
        assert!(is_stale_tmp_name("state.tmp.12345"));
        assert!(is_stale_tmp_name("config.tmp.9"));
        assert!(is_stale_tmp_name("projects.tmp.0"));
        assert!(!is_stale_tmp_name("state.json"));
        assert!(!is_stale_tmp_name("state.tmp."));
        assert!(!is_stale_tmp_name("state.tmp.abc"));
        assert!(!is_stale_tmp_name("notes.tmp.md"));
        assert!(is_stale_tmp_name("state.tmp.12345-7"));
        assert!(!is_stale_tmp_name("state.tmp.12345-"));
        assert!(!is_stale_tmp_name("state.tmp.12345-x"));
    }

    #[test]
    fn concurrent_writes_in_one_process_all_succeed() {
        const WRITERS: usize = 16;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let start = std::sync::Barrier::new(WRITERS);

        let results: Vec<anyhow::Result<()>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..WRITERS)
                .map(|n| {
                    let (path, start) = (&path, &start);
                    scope.spawn(move || {
                        start.wait();
                        atomic_write(path, format!("writer {n}").repeat(10_000).as_bytes())
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        let written = fs::read_to_string(&path).unwrap();
        assert!(
            (0..WRITERS).any(|n| written == format!("writer {n}").repeat(10_000)),
            "the file must hold one writer's whole payload"
        );
    }

    // --- Cursor cloud agents (bork-214) ---

    /// A `state.json` as written before cloud agents existed: one plain
    /// agentic issue with a session, a link and a PR, and one orchestrator.
    const PRE_CLOUD_STATE: &str = r#"{
  "issues": [
    {
      "id": "bork-1",
      "title": "Local work",
      "kind": "Agentic",
      "column": "InProgress",
      "agent_kind": "Claude",
      "agent_mode": "Build",
      "prompt": "Do the thing",
      "worktree": "bork-1-local-work",
      "done_at": null,
      "sessions": {
        "Claude": "sess-1"
      },
      "pruned_at": null,
      "setup_ran": true,
      "linear_links": [],
      "github_pr_links": [
        {
          "number": 42,
          "imported": false,
          "import_source": null
        }
      ],
      "linked_issues": [
        "bork-2"
      ]
    },
    {
      "id": "bork-2",
      "title": "Coordinate",
      "kind": "Orchestrator",
      "column": "Todo",
      "agent_kind": "OpenCode",
      "agent_mode": "Plan",
      "prompt": null,
      "worktree": null,
      "done_at": null,
      "sessions": {},
      "pruned_at": null,
      "setup_ran": false,
      "linear_links": [],
      "github_pr_links": [],
      "linked_issues": [
        "bork-1"
      ]
    }
  ],
  "last_prune_at": 1700000000
}"#;

    #[test]
    fn pre_cloud_state_loads_and_saves_byte_for_byte() {
        let dir = temp_project();
        fs::write(dir.path().join(".bork/state.json"), PRE_CLOUD_STATE).unwrap();

        let state = try_load_state(dir.path()).expect("pre-cloud state must load");
        assert_eq!(state.issues.len(), 2);
        assert!(state.issues.iter().all(|issue| issue.cloud.is_none()));

        save_state(&state, dir.path()).unwrap();
        let saved = fs::read_to_string(dir.path().join(".bork/state.json")).unwrap();
        assert_eq!(saved, PRE_CLOUD_STATE);
    }

    #[test]
    fn cloud_issue_survives_save_load() {
        use crate::types::{CloudAgent, CloudRunStatus, Column, Issue, IssueKind};

        let dir = temp_project();
        let cloud_issue = Issue {
            kind: IssueKind::Cloud,
            prompt: Some("Append one line to README.md".to_string()),
            cloud: Some(CloudAgent {
                agent_id: "bc-00000000-0000-4000-8000-000000000000".to_string(),
                created: true,
                run_id: Some("run-1".to_string()),
                url: Some("https://cursor.com/agents?id=bc-0".to_string()),
                repo_url: "https://github.com/acme/scratch".to_string(),
                starting_ref: Some("main".to_string()),
                branch: Some("cursor/readme-line".to_string()),
                last_run_status: Some(CloudRunStatus::Unknown("PAUSED".to_string())),
                archived: false,
                gone: false,
            }),
            ..Issue::new(
                "bork-3",
                "readme line",
                Column::InProgress,
                AgentKind::Cursor,
            )
        };
        let unconfirmed = Issue {
            kind: IssueKind::Cloud,
            cloud: Some(CloudAgent {
                agent_id: "bc-11111111-1111-4111-8111-111111111111".to_string(),
                repo_url: "git@github.com:acme/scratch.git".to_string(),
                ..Default::default()
            }),
            ..Issue::new("bork-4", "pending", Column::Todo, AgentKind::Cursor)
        };
        let state = AppState {
            issues: vec![cloud_issue.clone(), unconfirmed.clone()],
            last_prune_at: None,
            deleted_issues: Vec::new(),
        };

        save_state(&state, dir.path()).unwrap();
        let raw = fs::read_to_string(dir.path().join(".bork/state.json")).unwrap();
        assert!(raw.contains(r#""kind": "Cloud""#), "{raw}");
        assert!(raw.contains(r#""last_run_status": "PAUSED""#), "{raw}");

        let loaded = try_load_state(dir.path()).expect("cloud state must load");
        assert_eq!(loaded.issues, vec![cloud_issue, unconfirmed]);
    }

    #[test]
    fn cloud_agents_defaults_off() {
        let cfg = merge_to_app("", "");
        assert!(!cfg.cloud_agents);
        assert!(!AppConfig::default().cloud_agents);
    }

    #[test]
    fn cloud_agents_project_overrides_global() {
        assert!(merge_to_app("", "cloud_agents = true").cloud_agents);
        assert!(!merge_to_app("cloud_agents = true", "cloud_agents = false").cloud_agents);
    }

    #[test]
    fn app_config_serialization_omits_cloud_agents_when_off() {
        let mut cfg = merge_to_app("", "");
        let off = serde_json::to_string(&cfg).unwrap();
        assert!(!off.contains("cloud_agents"), "{off}");
        cfg.cloud_agents = true;
        let on = serde_json::to_string(&cfg).unwrap();
        assert!(on.contains(r#""cloud_agents":true"#), "{on}");
    }
}
