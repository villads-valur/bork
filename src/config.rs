use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::event_hooks::HookEvent;
use crate::global_config::global_config_dir;
use crate::toml_lite::{self, Table, Value};
use crate::types::{parse_agent_kind, parse_value_enum, AgentKind, AgentMode, DeletedIssue, Issue};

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
    /// Branch whose remote counterpart the header tracks and `p` pulls.
    /// The git poller fetches `origin/<base_branch>` every
    /// `base_fetch_interval_secs` and the header shows how far the main
    /// checkout is behind it. The indicator stays hidden when the remote
    /// branch does not exist.
    pub base_branch: String,
    pub base_fetch_interval_secs: u64,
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
    /// Per-agent launch overrides. Keyed by `AgentKind`. Use
    /// [`AppConfig::launch_args_for`] to resolve mode-specific args.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub agent_launch: HashMap<AgentKind, AgentLaunchConfig>,
    /// Shell commands from `[hooks]`, run when a card on the focused board
    /// changes (see `event_hooks`). Each event is set or overridden on its
    /// own, so a project can add one hook and keep the global others.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hooks: BTreeMap<HookEvent, String>,
    /// `hooks.*` keys that name no event, such as a typo, for the error log.
    #[serde(skip)]
    pub unknown_hook_keys: Vec<String>,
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
pub const DEFAULT_BASE_BRANCH: &str = "main";
/// A fetch is network I/O on the poll thread; 15 minutes keeps the indicator
/// honest without turning the poller into a fetch loop.
pub const DEFAULT_BASE_FETCH_INTERVAL_SECS: u64 = 900;

pub const DEFAULT_PROMPT_FALLBACK: &str = "The source code is in main/. Use `bork issue start \"Title\" --project <name-or-path> --prompt \"Details...\"` to spin off new issues with their own agents.";

pub const DEFAULT_STACK_REVIEW_PROMPT: &str = "Review this PR stack in dependency order. Read all members for context, focusing your review on the PRs where your review is requested. Check each PR against its own base, and check for bugs introduced by interactions between stack members. Report actionable findings against the relevant PR, with severity and file/line references. Do not submit reviews or modify code unless explicitly asked.";

pub const DEFAULT_REVIEW_PROMPT: &str = "Read the diff, check for correctness, regressions, missing tests, and edge cases. Summarize your findings. Use any code review skills that might be installed. Categorize call outs in High, Medium, Low importance. Add file name, linenumber to each call out.";

pub const DEFAULT_ORCHESTRATOR_PROMPT: &str = "You are an orchestrator agent: you coordinate work across multiple bork issues instead of writing code yourself. \
Maintain a planning file (path given below) that holds the overarching goal, a task breakdown, and a status log; keep it updated as work progresses. \
Break the goal into discrete issues and spawn each one with `bork issue start \"Title\" --project <name-or-path> --prompt \"Details...\"`, giving every issue a rich, self-contained prompt. \
Issues you spawn are automatically linked back to you (pass `--link <your-issue-id>` explicitly if a spawned issue ends up unlinked), so you can review just your sub-issues with `bork issue list --linked <your-issue-id> --json`. \
See what every agent is doing with `bork issue list --linked <your-issue-id>`, and what one asks with `bork issue show <id>`. \
Wait for them with `bork issue wait --linked <your-issue-id>` instead of polling: it returns when an agent asks something, finishes its turn, fails or exits, and prints the command for the next wait. Run it in the background if your tools allow that. \
Agents you spawn are told to report when they are done or blocked, and the wait prints that report. It is their own claim, and an agent that is idle without one has only ended its turn, so check the work before you treat the issue as done. \
If an agent is blocked on something you can't give it, tell the user, or report it yourself with `bork issue report --blocked \"<what you need>\"`. \
Answer or redirect an agent with `bork issue tell <id> \"your message\"`. It refuses while the agent is at a permission prompt or a question, which only the user can answer in that session. \
To read an agent's output, run `tmux capture-pane -p -t <session>` with the session `bork issue show <id>` prints. \
Do not create a worktree for yourself; the issues you spawn create their own when they have code to change. \
Pass `--base <branch>` only when an issue has to start on an existing branch.";

impl AppConfig {
    /// The built-in defaults for a project at `project_root`. This is the
    /// only place a setting's default is written: [`config_from_tables`]
    /// starts here and lays the config files on top.
    pub fn defaults_for(project_root: &Path) -> Self {
        Self {
            project_name: default_project_name(project_root),
            project_root: project_root.to_path_buf(),
            agent_kind: AgentKind::OpenCode,
            agent_mode: None,
            default_prompt: None,
            review_prompt: None,
            stack_review_prompt: None,
            orchestrator_prompt: None,
            setup_script: None,
            teardown_script: None,
            base_branch: DEFAULT_BASE_BRANCH.to_string(),
            base_fetch_interval_secs: DEFAULT_BASE_FETCH_INTERVAL_SECS,
            done_session_ttl: DEFAULT_DONE_SESSION_TTL,
            debug: false,
            auto_import_reviews: true,
            auto_import_authored_prs: true,
            agents_allowlist: None,
            prune_threshold: DEFAULT_PRUNE_THRESHOLD,
            auto_prune_check_interval: DEFAULT_AUTO_PRUNE_CHECK_INTERVAL,
            keep_deleted_days: DEFAULT_KEEP_DELETED_DAYS,
            agent_launch: HashMap::new(),
            hooks: BTreeMap::new(),
            unknown_hook_keys: Vec::new(),
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self::defaults_for(&find_project_root())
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
    let now = crate::clock::unix_now();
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
    global_setting("multiplexer")
}

/// `theme` from the global config file: `"classic"` (the default) or
/// `"august"`. Machine-wide only, like `multiplexer`.
pub fn theme_setting() -> Option<String> {
    global_setting("theme")
}

fn global_setting(key: &str) -> Option<String> {
    let contents = fs::read_to_string(global_config_path()).ok()?;
    setting_from(&contents, key)
}

fn setting_from(contents: &str, key: &str) -> Option<String> {
    let table = toml_lite::parse(contents);
    Some(table.get(key)?.as_str()?.trim().to_string())
}

/// Path of the legacy `agents.toml` file. Kept only so we can warn the user
/// once on startup; the file is no longer parsed.
pub fn legacy_agents_config_path() -> PathBuf {
    global_config_dir().join("agents.toml")
}

/// Which config file a key may be set in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Global and project file. The project value wins.
    Layered,
    /// Global file only, for machine-wide settings that have their own
    /// reader instead of an `AppConfig` field (see [`multiplexer_setting`]).
    Global,
}

/// Read and write access to one `AppConfig` field.
struct Slot<T: 'static> {
    get: fn(&AppConfig) -> &T,
    get_mut: fn(&mut AppConfig) -> &mut T,
}

macro_rules! slot {
    ($field:ident) => {
        Slot {
            get: |config| &config.$field,
            get_mut: |config| &mut config.$field,
        }
    };
}

/// A key's value type, with the `AppConfig` field it fills.
enum Field {
    Bool(Slot<bool>),
    U64(Slot<u64>),
    /// Free text. An empty string is a value (an empty prompt).
    Text(Slot<Option<String>>),
    /// Free text where an empty string means "not set in this file".
    NonEmptyText(Slot<Option<String>>),
    Name(Slot<String>),
    Agent(Slot<AgentKind>),
    Mode(Slot<Option<AgentMode>>),
    Agents(Slot<Option<Vec<AgentKind>>>),
    /// `tmux`, `rex` or `auto`. Not an `AppConfig` field.
    Multiplexer,
    /// `classic` or `august`. Not an `AppConfig` field.
    Theme,
}

/// One setting of `config.toml`. [`CONFIG_KEYS`] lists them all, and that
/// table is what reads the config files into an `AppConfig` and backs
/// `bork config get|set|list`.
pub struct ConfigKey {
    /// The spelling `bork config` prints and writes.
    pub name: &'static str,
    /// Other spellings accepted in config files and by `bork config`. When a
    /// file has both, `name` wins.
    pub aliases: &'static [&'static str],
    pub scope: Scope,
    /// Whether `bork config set` may write it.
    pub settable: bool,
    field: Field,
}

impl ConfigKey {
    const fn new(name: &'static str, field: Field) -> Self {
        Self {
            name,
            aliases: &[],
            scope: Scope::Layered,
            settable: true,
            field,
        }
    }

    const fn aliases(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self
    }

    const fn global_only(mut self) -> Self {
        self.scope = Scope::Global;
        self
    }

    const fn read_only(mut self) -> Self {
        self.settable = false;
        self
    }

    /// `name` first, then the aliases.
    fn spellings(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.name).chain(self.aliases.iter().copied())
    }

    /// This key's raw value in one config file.
    fn raw<'t>(&self, table: &'t Table) -> Option<&'t Value> {
        self.spellings().find_map(|spelling| table.get(spelling))
    }

    /// Store one file's value in `config`. An invalid value is skipped, so
    /// the field keeps what the layer below gave it.
    fn apply(&self, config: &mut AppConfig, value: &Value) {
        let text = || value.as_str().map(str::to_string);
        match &self.field {
            Field::Bool(slot) => slot.store(config, value.as_bool()),
            Field::U64(slot) => slot.store(config, value.as_u64()),
            Field::Text(slot) => slot.store(config, text().map(Some)),
            Field::NonEmptyText(slot) => {
                slot.store(config, text().filter(|s| !s.is_empty()).map(Some))
            }
            Field::Name(slot) => slot.store(config, text()),
            Field::Agent(slot) => slot.store(config, value.as_str().and_then(AgentKind::parse)),
            Field::Mode(slot) => {
                let mode = value.as_str().and_then(|s| parse_value_enum(s).ok());
                slot.store(config, mode.map(Some))
            }
            Field::Agents(slot) => {
                let agents = value.as_list().map(|names| {
                    names
                        .iter()
                        .filter_map(|name| AgentKind::parse(name))
                        .collect()
                });
                slot.store(config, agents.map(Some))
            }
            Field::Multiplexer | Field::Theme => {}
        }
    }

    /// The resolved value as `bork config get` prints it. Unset text and an
    /// unset agent list print as an empty string.
    pub fn display(&self, config: &AppConfig) -> String {
        match &self.field {
            Field::Bool(slot) => (slot.get)(config).to_string(),
            Field::U64(slot) => (slot.get)(config).to_string(),
            Field::Text(slot) | Field::NonEmptyText(slot) => {
                (slot.get)(config).clone().unwrap_or_default()
            }
            Field::Name(slot) => (slot.get)(config).clone(),
            Field::Agent(slot) => (slot.get)(config).to_string(),
            // Unset means "depends on the agent", so show what a new issue gets.
            Field::Mode(_) => crate::ops::default_agent_mode(
                config,
                crate::agent_config::default_agent_for(config),
            )
            .to_string(),
            Field::Agents(slot) => (slot.get)(config)
                .as_deref()
                .map(|agents| toml_lite::quote_list(&agent_names(agents)))
                .unwrap_or_default(),
            Field::Multiplexer => multiplexer_setting().unwrap_or_else(|| "tmux".to_string()),
            Field::Theme => theme_setting().unwrap_or_else(|| "classic".to_string()),
        }
    }

    /// Validate `input` from `bork config set` and render the TOML literal
    /// to write.
    fn literal(&self, input: &str) -> anyhow::Result<String> {
        match &self.field {
            Field::Bool(_) => match input {
                "true" | "false" => Ok(input.to_string()),
                _ => anyhow::bail!("expected 'true' or 'false', got '{input}'"),
            },
            Field::U64(_) => match input.parse::<u64>() {
                Ok(number) => Ok(number.to_string()),
                Err(_) => anyhow::bail!("expected a non-negative integer, got '{input}'"),
            },
            Field::Text(_) | Field::NonEmptyText(_) | Field::Name(_) => Ok(toml_lite::quote(input)),
            Field::Agent(_) => {
                let agent = parse_agent_kind(input).map_err(anyhow::Error::msg)?;
                Ok(toml_lite::quote(&agent.to_string()))
            }
            Field::Mode(_) => {
                let mode: AgentMode = parse_value_enum(input).map_err(anyhow::Error::msg)?;
                Ok(toml_lite::quote(&mode.to_string()))
            }
            Field::Agents(_) => {
                let input = input.trim();
                let list = if input.starts_with('[') {
                    input.to_string()
                } else {
                    format!("[{input}]")
                };
                let Value::List(names) = toml_lite::parse_value(&list) else {
                    anyhow::bail!("expected a comma-separated list of agents, got '{input}'");
                };
                let agents = names
                    .iter()
                    .map(|name| parse_agent_kind(name).map_err(anyhow::Error::msg))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok(toml_lite::quote_list(&agent_names(&agents)))
            }
            Field::Multiplexer => match input {
                "tmux" | "rex" | "auto" => Ok(toml_lite::quote(input)),
                _ => anyhow::bail!("unknown multiplexer '{input}' (expected tmux, rex, or auto)"),
            },
            Field::Theme => match crate::ui::theme::by_name(input) {
                Some(_) => Ok(toml_lite::quote(input)),
                None => anyhow::bail!(
                    "unknown theme '{input}' (expected one of {})",
                    crate::ui::theme::THEMES.map(|(name, _)| name).join(", ")
                ),
            },
        }
    }
}

impl<T> Slot<T> {
    fn store(&self, config: &mut AppConfig, parsed: Option<T>) {
        if let Some(value) = parsed {
            *(self.get_mut)(config) = value;
        }
    }
}

fn agent_names(agents: &[AgentKind]) -> Vec<String> {
    agents.iter().map(AgentKind::to_string).collect()
}

/// Every setting of `config.toml`, in the order `bork config list` prints
/// them. To add a setting: add the field to `AppConfig`, its default to
/// [`AppConfig::defaults_for`], and one entry here.
///
/// Not listed: `[agent.<name>]` launch args (see [`apply_agent_launch`]) and
/// `[backup]` (see `backup/config.rs`).
pub const CONFIG_KEYS: &[ConfigKey] = &[
    // Renaming a project changes its issue ids and tmux session names, so
    // that stays a deliberate edit of the file.
    ConfigKey::new("project_name", Field::Name(slot!(project_name))).read_only(),
    ConfigKey::new("agent_kind", Field::Agent(slot!(agent_kind))).aliases(&["default_agent"]),
    ConfigKey::new("agent_mode", Field::Mode(slot!(agent_mode))).aliases(&["default_mode"]),
    ConfigKey::new("agents", Field::Agents(slot!(agents_allowlist))),
    ConfigKey::new("default_prompt", Field::Text(slot!(default_prompt))),
    ConfigKey::new("review_prompt", Field::Text(slot!(review_prompt))),
    ConfigKey::new(
        "stack_review_prompt",
        Field::NonEmptyText(slot!(stack_review_prompt)),
    ),
    ConfigKey::new(
        "orchestrator_prompt",
        Field::Text(slot!(orchestrator_prompt)),
    ),
    ConfigKey::new("setup_script", Field::Text(slot!(setup_script))),
    ConfigKey::new("teardown_script", Field::Text(slot!(teardown_script))),
    ConfigKey::new("base_branch", Field::Name(slot!(base_branch))),
    ConfigKey::new(
        "base_fetch_interval_secs",
        Field::U64(slot!(base_fetch_interval_secs)),
    ),
    ConfigKey::new(
        "auto_import_reviews",
        Field::Bool(slot!(auto_import_reviews)),
    ),
    ConfigKey::new(
        "auto_import_authored_prs",
        Field::Bool(slot!(auto_import_authored_prs)),
    ),
    ConfigKey::new("done_session_ttl", Field::U64(slot!(done_session_ttl))),
    ConfigKey::new("prune_threshold", Field::U64(slot!(prune_threshold))),
    ConfigKey::new(
        "auto_prune_check_interval",
        Field::U64(slot!(auto_prune_check_interval)),
    ),
    ConfigKey::new("keep_deleted_days", Field::U64(slot!(keep_deleted_days))),
    ConfigKey::new("debug", Field::Bool(slot!(debug))),
    ConfigKey::new("multiplexer", Field::Multiplexer).global_only(),
    ConfigKey::new("theme", Field::Theme).global_only(),
];

/// Look a key up by its name or one of its aliases.
pub fn find_config_key(name: &str) -> Option<&'static ConfigKey> {
    CONFIG_KEYS
        .iter()
        .find(|key| key.spellings().any(|spelling| spelling == name))
}

pub fn load_config() -> AppConfig {
    let project_root = find_project_root();
    load_config_from(&project_root)
}

/// Load the global and project config files into an `AppConfig`. Missing
/// files are treated as empty.
pub fn load_config_from(project_root: &Path) -> AppConfig {
    config_from_tables(
        &read_table(&global_config_path()),
        &read_table(&config_path(project_root)),
        project_root,
    )
}

/// Build an `AppConfig` from the built-in defaults, then the global file,
/// then the project file. Each file only overrides what it sets with a valid
/// value, so a bad project value falls back to the global one.
fn config_from_tables(global: &Table, project: &Table, project_root: &Path) -> AppConfig {
    let mut config = AppConfig::defaults_for(project_root);
    for table in [global, project] {
        for key in CONFIG_KEYS {
            if let Some(value) = key.raw(table) {
                key.apply(&mut config, value);
            }
        }
        apply_agent_launch(&mut config.agent_launch, table);
        apply_hooks(&mut config, table);
    }
    config
}

fn default_project_name(project_root: &Path) -> String {
    project_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_string()
}

/// Read one config file. A missing file is an empty table.
fn read_table(path: &Path) -> Table {
    let contents = match read_or_empty(path) {
        Ok(contents) => contents,
        Err(err) => {
            // An unreadable config silently becoming "no config" would make
            // the user's settings vanish with no explanation.
            eprintln!("bork: warning: {err:#}");
            return Table::new();
        }
    };
    let (table, warnings) = toml_lite::parse_with_warnings(&contents);
    for warning in warnings {
        eprintln!("bork: warning: {}: {warning}", path.display());
    }
    table
}

/// Lay one file's `hooks.<event>` keys over the hooks from the layer below.
/// An empty command is kept, so a project can turn off a hook set in the
/// global file; it is never run. Keys naming no event are kept aside.
fn apply_hooks(config: &mut AppConfig, table: &Table) {
    for (key, value) in table {
        let Some(name) = key.strip_prefix("hooks.") else {
            continue;
        };
        let Ok(event) = parse_value_enum::<HookEvent>(name) else {
            if !config.unknown_hook_keys.contains(key) {
                config.unknown_hook_keys.push(key.clone());
            }
            continue;
        };
        if let Some(command) = value.as_str() {
            config.hooks.insert(event, command.to_string());
        }
    }
}

/// Lay one file's `agent.<name>.args` and `agent.<name>.mode.<mode>.args`
/// keys (`[agent.<name>]` sections arrive as these dotted keys) over the
/// launch config from the layer below. Each list replaces the one it names.
fn apply_agent_launch(launch: &mut HashMap<AgentKind, AgentLaunchConfig>, table: &Table) {
    for (key, value) in table {
        let Some(rest) = key.strip_prefix("agent.") else {
            continue;
        };
        let Some(args) = value.as_list() else {
            continue;
        };
        let mut parts = rest.split('.');
        let Some(kind) = parts.next().and_then(AgentKind::parse) else {
            continue;
        };
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some("args"), None, None, None) => {
                launch.entry(kind).or_default().args = args.to_vec();
            }
            (Some("mode"), Some(mode_name), Some("args"), None) => {
                if let Ok(mode) = parse_value_enum(mode_name) {
                    let entry = launch.entry(kind).or_default();
                    entry.mode_args.insert(mode, args.to_vec());
                }
            }
            _ => {}
        }
    }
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
/// the name `sweep_stale_tmp_files` reclaims and backups skip. A file being
/// replaced keeps its permissions.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    // The TUI saves from its main loop and from background threads, so the
    // pid alone would give two concurrent writers the same temp file.
    static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}-{seq}", std::process::id()));
    let result = (|| -> anyhow::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        // Before the content goes in, so a private file is never readable
        // by others in between.
        if let Ok(replaced) = fs::metadata(path) {
            file.set_permissions(replaced.permissions())?;
        }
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

/// `Ok(None)` without running `f` while another process holds the lock.
pub fn try_with_state_lock<T>(
    project_root: &Path,
    f: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<Option<T>> {
    let dir = config_dir(project_root);
    fs::create_dir_all(&dir)?;

    match flock_file(&dir.join("state.lock"), libc::LOCK_EX | libc::LOCK_NB) {
        Ok(_lock) => f().map(Some),
        Err(error) if error.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Open (creating if needed) `path` and take a blocking exclusive `flock` on
/// it. The lock is held until the returned file is dropped.
pub fn lock_exclusive(path: &Path) -> std::io::Result<fs::File> {
    flock_file(path, libc::LOCK_EX)
}

/// The project's lock for creating a worktree, held until the returned file
/// is dropped. `None` when it can't be taken, which never blocks the caller.
pub fn lock_worktree_creation(project_root: &Path) -> Option<fs::File> {
    lock_exclusive(&config_dir(project_root).join("worktree.lock")).ok()
}

/// Written after each full fetch a worktree creation runs. Its age says
/// whether the next one can skip the fetch.
pub fn worktree_fetch_marker(project_root: &Path) -> PathBuf {
    config_dir(project_root).join("worktree-fetched")
}

fn flock_file(path: &Path, operation: libc::c_int) -> std::io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    // SAFETY: the fd is a valid descriptor owned by `file` for the call's duration.
    if unsafe { libc::flock(file.as_raw_fd(), operation) } != 0 {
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

/// Validate `value` for `key` and write it to the project config file, or to
/// the global one (`~/.config/bork/config.toml`) with `global`. Returns the
/// file and the TOML literal written to it.
pub fn set_config_value(
    project_root: &Path,
    global: bool,
    key: &ConfigKey,
    value: &str,
) -> anyhow::Result<(PathBuf, String)> {
    if !key.settable {
        anyhow::bail!(
            "{} can't be set with `bork config set`; edit the config file instead",
            key.name
        );
    }
    if key.scope == Scope::Global && !global {
        anyhow::bail!("{} is a global setting; pass --global", key.name);
    }
    let literal = key.literal(value)?;
    let path = if global {
        global_config_path()
    } else {
        config_path(project_root)
    };

    // Write the spelling the file already uses, so it never holds a key and
    // its alias side by side.
    let table = toml_lite::parse(&read_or_empty(&path)?);
    let spelling = key
        .spellings()
        .find(|spelling| table.contains_key(*spelling))
        .unwrap_or(key.name);
    upsert_toml_file(&path, None, spelling, &literal)?;

    Ok((path, literal))
}

/// Set `key = literal` in the TOML file at `path`, keeping every other line
/// (see [`toml_lite::upsert`] for `section` and `literal`). Use this to edit
/// any TOML file on disk, ours or another tool's. A missing file and its
/// folder are created, and the write is atomic and goes through a symlink, so
/// a config linked from a dotfiles repo stays a link.
pub fn upsert_toml_file(
    path: &Path,
    section: Option<&str>,
    key: &str,
    literal: &str,
) -> anyhow::Result<()> {
    let updated = toml_lite::upsert(&read_or_empty(path)?, section, key, literal);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let target = symlink_target(path);
    // `atomic_write` renames over its target, which would also replace a
    // file the user made read-only.
    if target.exists() {
        fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .with_context(|| format!("writing {}", target.display()))?;
    }
    atomic_write(&target, updated.as_bytes())
}

/// The file `path` points at when it is a symlink (also one whose target
/// doesn't exist yet), else `path`. `atomic_write` renames over its target,
/// which would replace the link with a plain file.
fn symlink_target(path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    match (fs::read_link(path), path.parent()) {
        (Ok(link), Some(dir)) => dir.join(link),
        _ => path.to_path_buf(),
    }
}

/// A file's text, or `None` when it doesn't exist. Any other read error is
/// returned, so a file we can't read is never mistaken for a missing one.
pub fn read_if_exists(path: &Path) -> anyhow::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

/// A file's text, or an empty string when it doesn't exist. For files where
/// missing and empty mean the same, like a config file. Any other read error
/// is returned, so a file we can't read is never rewritten as if empty.
pub fn read_or_empty(path: &Path) -> anyhow::Result<String> {
    Ok(read_if_exists(path)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_file_reads_as_absent_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        assert_eq!(read_if_exists(&missing).unwrap(), None);
        assert_eq!(read_or_empty(&missing).unwrap(), "");

        let empty = dir.path().join("empty.toml");
        fs::write(&empty, "").unwrap();
        assert_eq!(read_if_exists(&empty).unwrap().as_deref(), Some(""));

        let written = dir.path().join("config.toml");
        fs::write(&written, "debug = true\n").unwrap();
        assert_eq!(read_or_empty(&written).unwrap(), "debug = true\n");

        // A path that exists but can't be read as a file is an error that
        // names it, not an empty file.
        let error = read_or_empty(dir.path()).unwrap_err();
        assert!(
            format!("{error:#}").starts_with(&format!("reading {}", dir.path().display())),
            "{error:#}"
        );
    }

    #[test]
    fn global_settings_read_their_top_level_key() {
        let contents = "multiplexer = \"auto\"\ntheme = \"august\"\n";

        assert_eq!(
            setting_from(contents, "multiplexer").as_deref(),
            Some("auto")
        );
        assert_eq!(setting_from(contents, "theme").as_deref(), Some("august"));
        assert_eq!(setting_from("debug = true\n", "theme"), None);
    }

    #[test]
    fn merge_hooks_per_event_so_a_project_overrides_or_clears_one() {
        let cfg = merge_to_app(
            "[hooks]\npr_merged = \"global-merged\"\ncard_moved = \"global-moved\"\nchecks_failed = \"global-failed\"\nnot_an_event = \"x\"\n",
            "[hooks]\npr_merged = \"project-merged\"\ncard_moved = \"\"\n",
        );
        let hooks: Vec<(HookEvent, &str)> = cfg
            .hooks
            .iter()
            .map(|(event, command)| (*event, command.as_str()))
            .collect();
        assert_eq!(
            hooks,
            vec![
                (HookEvent::PrMerged, "project-merged"),
                (HookEvent::ChecksFailed, "global-failed"),
                (HookEvent::CardMoved, ""),
            ]
        );
        assert_eq!(cfg.unknown_hook_keys, vec!["hooks.not_an_event"]);
    }

    fn merge_to_app(global: &str, project: &str) -> AppConfig {
        config_from_tables(
            &toml_lite::parse(global),
            &toml_lite::parse(project),
            Path::new("."),
        )
    }

    /// The config a lone project file gives.
    fn project_config(project: &str) -> AppConfig {
        merge_to_app("", project)
    }

    fn key(name: &str) -> &'static ConfigKey {
        find_config_key(name).unwrap()
    }

    // --- key table ---

    #[test]
    fn every_spelling_names_one_key() {
        let mut seen = HashSet::new();
        for key in CONFIG_KEYS {
            for spelling in key.spellings() {
                assert!(seen.insert(spelling), "{spelling} is listed twice");
                assert_eq!(find_config_key(spelling).unwrap().name, key.name);
            }
        }
        assert!(find_config_key("bogus").is_none());
    }

    #[test]
    fn every_settable_key_reads_back_what_set_writes() {
        let samples = [
            ("agent_kind", "Claude", "claude"),
            ("agent_mode", "PLAN", "plan"),
            ("agents", "codex, claude", r#"["codex", "claude"]"#),
            ("default_prompt", "say \"hi\"\n", "say \"hi\"\n"),
            ("review_prompt", "look", "look"),
            ("stack_review_prompt", "stack", "stack"),
            ("orchestrator_prompt", "plan it", "plan it"),
            ("setup_script", "npm install", "npm install"),
            (
                "teardown_script",
                "docker compose down",
                "docker compose down",
            ),
            ("base_branch", "develop", "develop"),
            ("base_fetch_interval_secs", "60", "60"),
            ("auto_import_reviews", "false", "false"),
            ("auto_import_authored_prs", "false", "false"),
            ("done_session_ttl", "600", "600"),
            ("prune_threshold", "15", "15"),
            ("auto_prune_check_interval", "3600", "3600"),
            ("keep_deleted_days", "0", "0"),
            ("debug", "true", "true"),
        ];
        let sampled: Vec<&str> = samples.iter().map(|(name, _, _)| *name).collect();
        let settable: Vec<&str> = CONFIG_KEYS
            .iter()
            .filter(|key| key.settable && key.scope == Scope::Layered)
            .map(|key| key.name)
            .collect();
        assert_eq!(sampled, settable, "add a sample for every new key");

        for (name, input, shown) in samples {
            let key = key(name);
            let line = format!("{name} = {}", key.literal(input).unwrap());
            let config = project_config(&line);
            assert_eq!(key.display(&config), shown, "{line}");
            assert_ne!(
                key.display(&merge_to_app("", "")),
                shown,
                "{name}: the sample must differ from the default"
            );
        }
    }

    #[test]
    fn set_rejects_values_of_the_wrong_type() {
        assert!(key("debug").literal("yes").is_err());
        assert!(key("done_session_ttl").literal("-1").is_err());
        assert!(key("agent_kind").literal("bogus").is_err());
        assert!(key("agent_mode").literal("fast").is_err());
        assert!(key("agents").literal("claude, bogus").is_err());
        assert_eq!(key("agents").literal("").unwrap(), "[]");
        assert_eq!(
            key("agents").literal(r#"["claude", "codex"]"#).unwrap(),
            r#"["claude", "codex"]"#
        );
    }

    #[test]
    fn multiplexer_takes_only_known_backends_and_is_global() {
        let multiplexer = key("multiplexer");
        for value in ["tmux", "rex", "auto"] {
            assert_eq!(multiplexer.literal(value).unwrap(), format!("\"{value}\""));
        }
        assert!(multiplexer.literal("Rex").is_err());

        let dir = temp_project();
        let err = set_config_value(dir.path(), false, multiplexer, "rex").unwrap_err();
        assert!(err.to_string().contains("--global"), "{err}");
        assert!(!config_path(dir.path()).exists());
    }

    #[test]
    fn theme_takes_only_known_themes_and_is_global() {
        let theme = key("theme");
        for value in ["classic", "august"] {
            assert_eq!(theme.literal(value).unwrap(), format!("\"{value}\""));
        }
        let err = theme.literal("loud").unwrap_err();
        assert!(err.to_string().contains("classic, august"), "{err}");

        let dir = temp_project();
        let err = set_config_value(dir.path(), false, theme, "august").unwrap_err();
        assert!(err.to_string().contains("--global"), "{err}");
    }

    #[test]
    fn unset_values_display_as_empty_or_the_effective_default() {
        let config = merge_to_app("", "");
        assert_eq!(key("default_prompt").display(&config), "");
        assert_eq!(key("agents").display(&config), "");
        assert_eq!(key("agents").display(&project_config("agents = []")), "[]");
        assert_eq!(key("project_name").display(&config), config.project_name);
        // No default_mode: opencode has no yolo mode, so new issues get build.
        let opencode_only = project_config("agents = [\"opencode\"]\nagent_kind = \"opencode\"");
        assert_eq!(key("agent_mode").display(&opencode_only), "build");
    }

    #[test]
    fn invalid_project_value_falls_back_to_the_global_value() {
        let cfg = merge_to_app(
            r#"
done_session_ttl = 600
debug = true
default_agent = "claude"
default_mode = "plan"
agents = ["codex"]
"#,
            r#"
done_session_ttl = "soon"
debug = "maybe"
agent_kind = "bogus"
agent_mode = "fast"
agents = "claude"
"#,
        );
        assert_eq!(cfg.done_session_ttl, 600);
        assert!(cfg.debug);
        assert_eq!(cfg.agent_kind, AgentKind::Claude);
        assert_eq!(cfg.agent_mode, Some(AgentMode::Plan));
        assert_eq!(cfg.agents_allowlist, Some(vec![AgentKind::Codex]));
    }

    #[test]
    fn invalid_value_without_a_global_one_keeps_the_default() {
        let cfg = project_config("keep_deleted_days = -3\nauto_import_reviews = \"nope\"");
        assert_eq!(cfg.keep_deleted_days, DEFAULT_KEEP_DELETED_DAYS);
        assert!(cfg.auto_import_reviews);
    }

    #[test]
    fn name_wins_over_its_alias_within_a_file_only() {
        let both = project_config("default_agent = \"codex\"\nagent_kind = \"claude\"");
        assert_eq!(both.agent_kind, AgentKind::Claude);

        // The project file wins whichever spelling each file uses.
        let cfg = merge_to_app(
            "agent_kind = \"claude\"\nagent_mode = \"plan\"",
            "default_agent = \"codex\"\ndefault_mode = \"build\"",
        );
        assert_eq!(cfg.agent_kind, AgentKind::Codex);
        assert_eq!(cfg.agent_mode, Some(AgentMode::Build));
    }

    #[test]
    fn empty_stack_review_prompt_inherits_but_other_empty_prompts_override() {
        let cfg = merge_to_app(
            "stack_review_prompt = \"global stack\"\ndefault_prompt = \"global default\"",
            "stack_review_prompt = \"\"\ndefault_prompt = \"\"",
        );
        assert_eq!(cfg.stack_review_prompt.as_deref(), Some("global stack"));
        assert_eq!(cfg.default_prompt.as_deref(), Some(""));
    }

    #[test]
    fn default_config_matches_an_empty_config_file() {
        let defaults = AppConfig::defaults_for(Path::new("/tmp/myproject"));
        assert_eq!(defaults.project_name, "myproject");
        assert_eq!(defaults.project_root, Path::new("/tmp/myproject"));
        let empty = config_from_tables(&Table::new(), &Table::new(), Path::new("/tmp/myproject"));
        assert_eq!(
            serde_json::to_string(&empty).unwrap(),
            serde_json::to_string(&defaults).unwrap()
        );
    }

    // --- bork config set ---

    #[test]
    fn set_config_value_writes_the_validated_literal_to_the_project_file() {
        let dir = temp_project();
        let path = config_path(dir.path());
        fs::write(&path, "# mine\nproject_name = \"bork\"\n").unwrap();

        let (written_to, literal) =
            set_config_value(dir.path(), false, key("agent_kind"), "Claude").unwrap();
        assert_eq!(written_to, path);
        assert_eq!(literal, "\"claude\"");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\nproject_name = \"bork\"\nagent_kind = \"claude\"\n"
        );
    }

    #[test]
    fn set_config_value_updates_the_spelling_the_file_already_uses() {
        let dir = temp_project();
        let path = config_path(dir.path());
        fs::write(&path, "default_mode = \"plan\"\n").unwrap();

        // Asked for by name or by alias, the one existing line is updated.
        set_config_value(dir.path(), false, key("agent_mode"), "build").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "default_mode = \"build\"\n"
        );
        set_config_value(dir.path(), false, key("default_mode"), "yolo").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "default_mode = \"yolo\"\n"
        );
    }

    #[test]
    fn set_config_value_refuses_read_only_keys_and_bad_values() {
        let dir = temp_project();
        let err = set_config_value(dir.path(), false, key("project_name"), "x").unwrap_err();
        assert!(err.to_string().contains("edit the config file"), "{err}");
        assert!(set_config_value(dir.path(), false, key("debug"), "yes").is_err());
        assert!(!config_path(dir.path()).exists());
    }

    // --- writing files ---

    #[test]
    fn upsert_toml_file_creates_a_missing_file_and_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".codex").join("config.toml");
        upsert_toml_file(&path, Some("features"), "codex_hooks", "true").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[features]\ncodex_hooks = true\n"
        );
    }

    #[test]
    fn upsert_toml_file_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-config.toml");
        let link = dir.path().join("config.toml");
        fs::write(&real, "model = \"x\"\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        upsert_toml_file(&link, None, "debug", "true").unwrap();

        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(
            fs::read_to_string(&real).unwrap(),
            "model = \"x\"\ndebug = true\n"
        );
    }

    #[test]
    fn upsert_toml_file_keeps_a_symlink_whose_target_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-config.toml");
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink("dotfiles-config.toml", &link).unwrap();

        upsert_toml_file(&link, None, "debug", "true").unwrap();

        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "debug = true\n");
    }

    #[test]
    fn upsert_toml_file_refuses_a_read_only_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "debug = false\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();

        assert!(upsert_toml_file(&path, None, "debug", "true").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "debug = false\n");
    }

    #[test]
    fn upsert_toml_file_leaves_an_unreadable_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Not UTF-8, so it can't be read as text.
        fs::write(&path, [b'a', 0xff, b'\n']).unwrap();

        assert!(upsert_toml_file(&path, None, "debug", "true").is_err());
        assert_eq!(fs::read(&path).unwrap(), [b'a', 0xff, b'\n']);
    }

    #[test]
    fn atomic_write_keeps_the_permissions_of_the_file_it_replaces() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        atomic_write(&path, b"new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // --- reading config files ---

    #[test]
    fn project_config_with_done_session_ttl() {
        let p = project_config(
            r#"
project_name = "myproject"
agent_kind = "opencode"
done_session_ttl = "600"
"#,
        );
        assert_eq!(p.done_session_ttl, 600);
    }

    #[test]
    fn project_config_without_done_session_ttl() {
        let p = project_config(
            r#"
project_name = "myproject"
agent_kind = "opencode"
"#,
        );
        assert_eq!(p.done_session_ttl, DEFAULT_DONE_SESSION_TTL);
    }

    #[test]
    fn project_config_basic_fields() {
        let p = project_config(
            r#"
project_name = "bork"
agent_kind = "claude"
default_prompt = "Do the thing"
review_prompt = "Review the thing"
"#,
        );
        assert_eq!(p.project_name, "bork");
        assert_eq!(p.agent_kind, AgentKind::Claude);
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
    fn project_config_review_prompt() {
        let p = project_config(r#"review_prompt = "Look closely""#);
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
    fn project_config_orchestrator_prompt() {
        let p = project_config(r#"orchestrator_prompt = "Coordinate the swarm""#);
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
    fn project_config_setup_and_teardown_scripts() {
        let p = project_config(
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
    fn project_config_default_agent_alias() {
        let p = project_config(r#"default_agent = "claude""#);
        assert_eq!(p.agent_kind, AgentKind::Claude);
    }

    #[test]
    fn project_config_agent_mode() {
        let p = project_config(r#"agent_mode = "yolo""#);
        assert_eq!(p.agent_mode, Some(AgentMode::Yolo));
    }

    #[test]
    fn project_config_default_mode_alias() {
        let p = project_config(r#"default_mode = "build""#);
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
    fn project_config_codex_agent_kind() {
        let p = project_config(r#"agent_kind = "codex""#);
        assert_eq!(p.agent_kind, AgentKind::Codex);
    }

    #[test]
    fn project_config_empty_yields_the_defaults() {
        let p = project_config("");
        assert_eq!(p.project_name, default_project_name(Path::new(".")));
        assert_eq!(p.agent_kind, AgentKind::OpenCode);
        assert!(p.default_prompt.is_none());
        assert!(p.review_prompt.is_none());
        assert!(p.setup_script.is_none());
        assert!(p.teardown_script.is_none());
        assert_eq!(p.done_session_ttl, DEFAULT_DONE_SESSION_TTL);
        assert!(!p.debug);
        assert!(p.agents_allowlist.is_none());
    }

    #[test]
    fn project_config_ignores_comments_and_blanks() {
        let p = project_config(
            r#"
# This is a comment
project_name = "test"

# Another comment
agent_kind = "opencode"
"#,
        );
        assert_eq!(p.project_name, "test");
    }

    #[test]
    fn project_config_invalid_ttl_keeps_the_default() {
        let p = project_config(r#"done_session_ttl = "notanumber""#);
        assert_eq!(p.done_session_ttl, DEFAULT_DONE_SESSION_TTL);
    }

    #[test]
    fn project_config_debug_true() {
        let p = project_config("debug = true");
        assert!(p.debug);
    }

    #[test]
    fn project_config_debug_quoted_true() {
        let p = project_config(r#"debug = "true""#);
        assert!(p.debug);
    }

    #[test]
    fn project_config_auto_import_flags() {
        let p = project_config(
            r#"
auto_import_reviews = false
auto_import_authored_prs = true
"#,
        );
        assert!(!p.auto_import_reviews);
        assert!(p.auto_import_authored_prs);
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
    fn project_config_agents_allowlist_array() {
        let p = project_config(r#"agents = ["claude", "opencode"]"#);
        assert_eq!(
            p.agents_allowlist,
            Some(vec![AgentKind::Claude, AgentKind::OpenCode])
        );
    }

    #[test]
    fn project_config_agents_allowlist_skips_unknown() {
        let p = project_config(r#"agents = ["claude", "bogus", "opencode"]"#);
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
    fn project_config_prune_keys() {
        let p = project_config(
            r#"
prune_threshold = 15
auto_prune_check_interval = 3600
"#,
        );
        assert_eq!(p.prune_threshold, 15);
        assert_eq!(p.auto_prune_check_interval, 3600);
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
    fn project_config_agent_base_args_from_section() {
        let p = project_config(
            r#"
[agent.claude]
args = ["--dangerously-skip-permissions"]
"#,
        );
        let claude = p.agent_launch.get(&AgentKind::Claude).unwrap();
        assert_eq!(
            claude.args,
            vec!["--dangerously-skip-permissions".to_string()]
        );
        assert!(claude.mode_args.is_empty());
    }

    #[test]
    fn project_config_agent_mode_args_replace_builtins() {
        let p = project_config(
            r#"
[agent.claude.mode.build]
args = ["--dangerously-skip-permissions"]
"#,
        );
        let claude = p.agent_launch.get(&AgentKind::Claude).unwrap();
        assert!(claude.args.is_empty());
        assert_eq!(
            claude.mode_args.get(&AgentMode::Build).map(Vec::as_slice),
            Some(&["--dangerously-skip-permissions".to_string()][..])
        );
    }

    #[test]
    fn project_config_supports_dotted_keys() {
        let p = project_config(r#"agent.codex.mode.yolo.args = ["--bypass"]"#);
        let codex = p.agent_launch.get(&AgentKind::Codex).unwrap();
        assert_eq!(
            codex.mode_args.get(&AgentMode::Yolo).map(Vec::as_slice),
            Some(&["--bypass".to_string()][..])
        );
    }

    #[test]
    fn project_config_ignores_unknown_agent_or_mode() {
        let p = project_config(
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

    /// A `state.json` as an older bork wrote it: one plain agentic issue
    /// with a session, a link and a PR, and one orchestrator.
    const OLDER_STATE: &str = r#"{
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
    fn older_state_loads_and_saves_byte_for_byte() {
        let dir = temp_project();
        fs::write(dir.path().join(".bork/state.json"), OLDER_STATE).unwrap();

        let state = try_load_state(dir.path()).expect("older state must load");
        assert_eq!(state.issues.len(), 2);

        save_state(&state, dir.path()).unwrap();
        let saved = fs::read_to_string(dir.path().join(".bork/state.json")).unwrap();
        assert_eq!(saved, OLDER_STATE);
    }

    #[test]
    fn state_with_a_leftover_cloud_field_loads_and_drops_it_on_save() {
        let dir = temp_project();
        let with_cloud = OLDER_STATE.replacen(
            r#""worktree": "bork-1-local-work","#,
            r#""worktree": "bork-1-local-work",
      "cloud": {
        "agent_id": "bc-00000000-0000-4000-8000-000000000000",
        "created": true,
        "repo_url": "https://github.com/acme/scratch",
        "last_run_status": "FINISHED"
      },"#,
            1,
        );
        assert_ne!(with_cloud, OLDER_STATE);
        fs::write(dir.path().join(".bork/state.json"), with_cloud).unwrap();

        let state = try_load_state(dir.path()).expect("a leftover cloud field must load");
        assert_eq!(state.issues[0].id, "bork-1");
        assert_eq!(
            state.issues[0].worktree.as_deref(),
            Some("bork-1-local-work")
        );

        save_state(&state, dir.path()).unwrap();
        let saved = fs::read_to_string(dir.path().join(".bork/state.json")).unwrap();
        assert_eq!(saved, OLDER_STATE);
    }

    #[test]
    fn config_with_a_leftover_cloud_agents_key_loads_without_a_warning() {
        let leftover = "cloud_agents = true\nbase_branch = \"develop\"\n";
        let (_, warnings) = toml_lite::parse_with_warnings(leftover);
        assert_eq!(warnings, Vec::<String>::new());

        let config = merge_to_app(leftover, leftover);
        assert_eq!(config.base_branch, "develop");
        assert_eq!(
            serde_json::to_value(&config).unwrap(),
            serde_json::to_value(merge_to_app("", "base_branch = \"develop\"")).unwrap()
        );
    }
}
