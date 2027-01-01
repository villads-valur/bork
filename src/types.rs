use std::collections::BTreeMap;
use std::fmt;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Parse the CLI name of a `ValueEnum` (`Column`, `AgentMode`, `IssueKind`,
/// `HookEvent`) outside a clap flag, e.g. a config value or a positional
/// argument. Takes the same names and aliases as the flags, ignoring case and
/// surrounding whitespace. The error lists the accepted names.
pub fn parse_value_enum<T: ValueEnum>(value: &str) -> Result<T, String> {
    T::from_str(value.trim(), true).map_err(|_| {
        let names: Vec<String> = T::value_variants()
            .iter()
            .filter_map(ValueEnum::to_possible_value)
            .map(|possible| possible.get_name().to_string())
            .collect();
        format!("unknown value '{value}' (expected {})", names.join(", "))
    })
}

/// [`AgentKind::parse`] with an error that lists the agents, for `--agent`
/// flags and `bork config set`. Agent names come from the provider registry,
/// so `AgentKind` is not a `ValueEnum`.
pub fn parse_agent_kind(value: &str) -> Result<AgentKind, String> {
    AgentKind::parse(value).ok_or_else(|| {
        format!(
            "Unknown agent '{}'. Options: {}",
            value,
            crate::external::agent::display_names_csv()
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
pub enum Column {
    #[serde(alias = "Planning")]
    #[value(aliases = ["to-do", "to_do"])]
    Todo,
    #[value(aliases = ["in_progress", "inprogress"])]
    InProgress,
    #[value(aliases = ["code_review", "codereview", "review"])]
    CodeReview,
    Done,
}

impl Column {
    pub const ALL: [Column; 4] = [
        Column::Todo,
        Column::InProgress,
        Column::CodeReview,
        Column::Done,
    ];

    pub fn index(self) -> usize {
        match self {
            Column::Todo => 0,
            Column::InProgress => 1,
            Column::CodeReview => 2,
            Column::Done => 3,
        }
    }

    pub fn from_index(i: usize) -> Option<Column> {
        match i {
            0 => Some(Column::Todo),
            1 => Some(Column::InProgress),
            2 => Some(Column::CodeReview),
            3 => Some(Column::Done),
            _ => None,
        }
    }

    pub fn next(self) -> Option<Column> {
        Column::from_index(self.index() + 1)
    }

    pub fn prev(self) -> Option<Column> {
        if self.index() == 0 {
            None
        } else {
            Column::from_index(self.index() - 1)
        }
    }
}

impl fmt::Display for Column {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Column::Todo => write!(f, "To Do"),
            Column::InProgress => write!(f, "In Progress"),
            Column::CodeReview => write!(f, "Code Review"),
            Column::Done => write!(f, "Done"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AgentKind {
    OpenCode,
    Claude,
    Codex,
    Pi,
    Cursor,
}

impl AgentKind {
    pub const ALL: [AgentKind; 5] = [
        AgentKind::OpenCode,
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Pi,
        AgentKind::Cursor,
    ];

    /// The exec / PATH-probe name for this agent, sourced from the provider
    /// registry so binary names live in one place.
    pub fn command(self) -> &'static str {
        crate::external::agent::binary(self)
    }

    /// Whether this agent has bork-managed plan/build/yolo modes. Pi has a
    /// single mode, so the dialog hides the mode picker for it. Sourced from
    /// the provider registry.
    pub fn has_modes(self) -> bool {
        crate::external::agent::has_modes(self)
    }

    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_lowercase();
        AgentKind::ALL
            .into_iter()
            .find(|kind| crate::external::agent::parse_aliases(*kind).contains(&value.as_str()))
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", crate::external::agent::display_name(*self))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum)]
pub enum AgentMode {
    Plan,
    Build,
    /// Claude/Codex-only: launches with dangerous no-prompt mode
    Yolo,
}

impl AgentMode {
    /// Cycles Plan → Build → Plan (for OpenCode, which has no yolo mode).
    pub fn toggle(self) -> Self {
        match self {
            AgentMode::Plan => AgentMode::Build,
            AgentMode::Build | AgentMode::Yolo => AgentMode::Plan,
        }
    }

    /// Cycles Plan → Build → Yolo → Plan (for Claude and Codex).
    pub fn next_for_yolo_agents(self) -> Self {
        match self {
            AgentMode::Plan => AgentMode::Build,
            AgentMode::Build => AgentMode::Yolo,
            AgentMode::Yolo => AgentMode::Plan,
        }
    }
}

impl fmt::Display for AgentMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentMode::Plan => write!(f, "plan"),
            AgentMode::Build => write!(f, "build"),
            AgentMode::Yolo => write!(f, "yolo"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrImportSource {
    Authored,
    ReviewRequested,
}

impl fmt::Display for PrImportSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrImportSource::Authored => write!(f, "authored"),
            PrImportSource::ReviewRequested => write!(f, "review"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
pub enum IssueKind {
    #[default]
    Agentic,
    #[value(name = "todo", aliases = ["non-agentic", "nonagentic"])]
    NonAgentic,
    /// Coordinates work across multiple bork issues: maintains a plan file,
    /// spawns issues via `bork issue start`, and monitors their agents.
    #[value(aliases = ["orch", "planner"])]
    Orchestrator,
}

impl IssueKind {
    /// Whether this kind launches a local agent session.
    pub fn is_agentic(self) -> bool {
        matches!(self, Self::Agentic | Self::Orchestrator)
    }

    /// Whether this kind can link Linear projects. Single owner of the
    /// "orchestrators only" rule the dialog, picker, CLI and prompt follow.
    pub fn links_linear_projects(self) -> bool {
        self == Self::Orchestrator
    }
}

impl fmt::Display for IssueKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agentic => write!(f, "Agentic"),
            Self::NonAgentic => write!(f, "Todo"),
            Self::Orchestrator => write!(f, "Orchestrator"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AgentStatus {
    #[default]
    Stopped,
    Idle,
    Busy,
    WaitingInput,
    WaitingPermission,
    WaitingApproval,
    Error,
    /// The session is alive but its agent exited, leaving the pane at its
    /// shell. Derived by the board, never written by a hook.
    Exited,
    /// The session is alive and bork can't tell what its agent is doing: it
    /// never reported, or it has been Busy without a word for a long time.
    /// Derived by the board, never written by a hook.
    Unknown,
}

impl AgentStatus {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Stopped => "◌",
            Self::Idle => "○",
            Self::Busy => "●",
            Self::WaitingInput | Self::WaitingPermission | Self::WaitingApproval => "◈",
            Self::Error => "✗",
            Self::Exited => "◌",
            Self::Unknown => "○",
        }
    }
}

impl fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => write!(f, "stopped"),
            Self::Idle => write!(f, "idle"),
            Self::Busy => write!(f, "busy"),
            Self::WaitingInput => write!(f, "waiting for input"),
            Self::WaitingPermission => write!(f, "needs permission"),
            Self::WaitingApproval => write!(f, "needs approval"),
            Self::Error => write!(f, "error"),
            Self::Exited => write!(f, "agent exited"),
            Self::Unknown => write!(f, "no status"),
        }
    }
}

impl AgentStatus {
    /// Whether the agent is done working for now, so that its report is the
    /// latest word.
    pub fn has_ended_its_turn(self) -> bool {
        matches!(self, Self::Idle | Self::Stopped | Self::Exited)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentStatusInfo {
    pub status: AgentStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// What a waiting agent asks: the question, or the tool call it wants
    /// approved. One line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// The question the agent's last turn ended on, if its last line was one.
    /// Status files written by older hooks hold its first line instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// When that turn ended, in milliseconds like `updated_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replied_at: Option<u64>,
    pub updated_at: u64,
}

/// What an agent said about its work with `bork issue report`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueReport {
    pub outcome: ReportOutcome,
    pub text: String,
    /// In milliseconds since the epoch, like the agent's status.
    pub at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportOutcome {
    Done,
    /// It can't go on without something from someone else.
    Blocked,
}

impl fmt::Display for ReportOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Done => "done",
            Self::Blocked => "blocked",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorktreeStatus {
    pub staged: usize,
    pub unstaged: usize,
}

impl WorktreeStatus {
    pub fn is_clean(&self) -> bool {
        self.staged == 0 && self.unstaged == 0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkedLinear {
    pub id: String,
    pub identifier: String,
    pub url: String,
    #[serde(default)]
    pub imported: bool,
}

impl LinkedLinear {
    /// A link known only by its identifier, for when Linear can't be asked
    /// for the rest. `Project::linear_url` works out a URL for these.
    pub fn bare(identifier: &str) -> Self {
        Self {
            id: String::new(),
            identifier: identifier.to_uppercase(),
            url: String::new(),
            imported: false,
        }
    }
}

/// A Linear project tied to an orchestrator issue. Projects have no
/// `VIL-123`-style identifier; `slug` is the `slugId` from the project URL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkedLinearProject {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub imported: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkedGithubPr {
    pub number: u32,
    #[serde(default)]
    pub imported: bool,
    #[serde(default)]
    pub import_source: Option<PrImportSource>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StackReviewImport {
    pub stack_number: u32,
    pub requested_prs: Vec<u32>,
    pub generated_prompt: String,
}

/// Original auto-import values used to identify cards safe to reconcile into a stack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrImportBaseline {
    pub title: String,
    pub prompt: Option<String>,
    pub agent_kind: AgentKind,
    /// Missing in states saved before imports followed `default_mode`; those
    /// cards were always created in plan mode.
    #[serde(default = "plan_mode")]
    pub agent_mode: AgentMode,
    pub number: u32,
    pub source: PrImportSource,
}

fn plan_mode() -> AgentMode {
    AgentMode::Plan
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub kind: IssueKind,
    pub column: Column,
    pub agent_kind: AgentKind,
    pub agent_mode: AgentMode,
    pub prompt: Option<String>,
    /// Model passed to the agent's `--model` flag. Cleared on agent switch,
    /// since model names are agent-specific.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub done_at: Option<u64>,
    /// Agent session IDs keyed by the agent that created them. Switching
    /// agents keeps every agent's session resumable; only the entry for the
    /// current `agent_kind` is ever used to resume.
    #[serde(default)]
    pub sessions: BTreeMap<AgentKind, String>,
    /// Timestamp of the last time this issue's worktree was pruned.
    /// Cleared when a new worktree is assigned.
    #[serde(default)]
    pub pruned_at: Option<u64>,
    /// Whether the worktree setup script has run for this issue. Set when a
    /// launch command that included the setup prefix was sent — independent
    /// of session-id capture, which is best effort and can miss.
    #[serde(default)]
    pub setup_ran: bool,

    // --- New multi-link fields ---
    #[serde(default)]
    pub linear_links: Vec<LinkedLinear>,
    /// Linear projects this orchestrator drives. Only orchestrators carry
    /// these; `set_kind` clears them when the issue leaves that kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linear_projects: Vec<LinkedLinearProject>,
    #[serde(default)]
    pub github_pr_links: Vec<LinkedGithubPr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_stack: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_import_baseline: Option<PrImportBaseline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_review_import: Option<StackReviewImport>,
    /// The title a card imported from Linear last took from its ticket or
    /// project, so a title the user edited since can be told apart. Missing
    /// in older states, where the first poll that matches fills it in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear_title: Option<String>,

    /// IDs of other issues in the same project this one is tied to.
    /// Links are symmetric: each side stores the other's id.
    #[serde(default)]
    pub linked_issues: Vec<String>,

    /// Hides the issues linked to this orchestrator from the board (see
    /// `ops::rolled_up_group`). Only orchestrators carry it; `set_kind` clears
    /// it when the issue leaves that kind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rolled_up: bool,

    /// Set when the card's authored PR closed while its session was still
    /// running and sync moved it to Done instead of removing it. The Done
    /// TTL leaves such a session alone, and sync never moves the card again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parked_after_pr_close: bool,

    /// The kind crossed the orchestrator boundary and the agent's conversation
    /// was kept, but the agent hasn't been told about its new role yet (see
    /// `agent::deliver_kind_brief`). Set by `set_kind`; cleared once a live
    /// session was told, or by the next launch, which resumes with the brief.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kind_brief_pending: bool,

    /// The last `bork issue report`, until the agent gets another prompt
    /// (`ops::drop_report`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<IssueReport>,

    // --- Legacy singular fields (read-only, for migration from old state.json) ---
    #[serde(default, skip_serializing)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing)]
    pub linear_id: Option<String>,
    #[serde(default, skip_serializing)]
    pub linear_identifier: Option<String>,
    #[serde(default, skip_serializing)]
    pub linear_url: Option<String>,
    #[serde(default, skip_serializing)]
    pub linear_imported: bool,
    #[serde(default, skip_serializing)]
    pub pr_number: Option<u32>,
    #[serde(default, skip_serializing, alias = "github_imported")]
    pub pr_imported: bool,
    #[serde(default, skip_serializing)]
    pub pr_import_source: Option<PrImportSource>,
}

/// The user-supplied fields for a brand-new issue, shared by the CLI
/// (`ops::create_issue`) and the TUI dialog create path. Feed it to
/// [`Issue::build`] so both paths apply the same creation invariants (notably
/// stamping `done_at` for a Done-column creation).
pub struct IssueDraft {
    pub id: String,
    pub title: String,
    pub column: Column,
    pub agent_kind: AgentKind,
    pub kind: IssueKind,
    pub agent_mode: AgentMode,
    pub prompt: Option<String>,
    pub model: Option<String>,
}

/// An issue removed from the board but kept restorable until it is purged.
/// The issue is stored as it was, including its sessions, PR/Linear links and
/// `linked_issues`, so a restore can put the links on both sides back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeletedIssue {
    pub issue: Issue,
    pub deleted_at: u64,
}

impl Issue {
    /// Baseline issue with all optional/legacy fields empty. Combine with
    /// struct update syntax for variations:
    /// `Issue { prompt: Some(p), ..Issue::new(id, title, column, agent) }`.
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        column: Column,
        agent_kind: AgentKind,
    ) -> Self {
        Issue {
            id: id.into(),
            title: title.into(),
            kind: IssueKind::Agentic,
            column,
            agent_kind,
            agent_mode: AgentMode::Plan,
            prompt: None,
            model: None,
            worktree: None,
            done_at: None,
            sessions: BTreeMap::new(),
            pruned_at: None,
            setup_ran: false,
            linear_links: Vec::new(),
            linear_projects: Vec::new(),
            github_pr_links: Vec::new(),
            github_stack: None,
            pr_import_baseline: None,
            stack_review_import: None,
            linear_title: None,
            linked_issues: Vec::new(),
            parked_after_pr_close: false,
            kind_brief_pending: false,
            report: None,
            rolled_up: false,
            session_id: None,
            linear_id: None,
            linear_identifier: None,
            linear_url: None,
            linear_imported: false,
            pr_number: None,
            pr_imported: false,
            pr_import_source: None,
        }
    }

    pub fn is_untouched_pr_import(&self) -> bool {
        let Some(baseline) = &self.pr_import_baseline else {
            return false;
        };
        let expected = Self {
            prompt: baseline.prompt.clone(),
            github_pr_links: vec![LinkedGithubPr {
                number: baseline.number,
                imported: true,
                import_source: Some(baseline.source),
            }],
            pr_import_baseline: Some(baseline.clone()),
            agent_mode: baseline.agent_mode,
            ..Self::new(
                &self.id,
                &baseline.title,
                Column::CodeReview,
                baseline.agent_kind,
            )
        };
        self == &expected
    }

    /// Build a fresh issue from a `draft`, stamping `done_at` with `now` when
    /// it is created directly in the Done column. Both the CLI
    /// (`ops::create_issue`) and the TUI dialog create path go through this so
    /// a Done-column creation can't drift on the timestamp (previously the
    /// TUI relied on the `Project::new` backfill to self-heal).
    pub fn build(draft: IssueDraft, now: u64) -> Self {
        let IssueDraft {
            id,
            title,
            column,
            agent_kind,
            kind,
            agent_mode,
            prompt,
            model,
        } = draft;
        Issue {
            kind,
            agent_mode,
            prompt,
            model,
            done_at: (column == Column::Done).then_some(now),
            ..Issue::new(id, title, column, agent_kind)
        }
    }

    pub fn popup_title(&self) -> String {
        format!("{}: {}", self.id, self.title)
    }

    pub fn session_name(&self, project_name: &str) -> String {
        format!("{}-{}", project_name, self.id.to_lowercase())
    }

    /// Move the issue to `column`, keeping `done_at` in sync with the Done
    /// column: it is stamped with `now` on the first entry into Done and
    /// cleared on the way out. This is the single owner of the `done_at`
    /// invariant so the CLI (`ops`) and TUI (`app`) can't drift on it. `now`
    /// is injected (unix epoch seconds) to keep the method pure and testable.
    pub fn move_to_column(&mut self, column: Column, now: u64) {
        let was_done = self.column == Column::Done;
        let now_done = column == Column::Done;
        self.column = column;
        if now_done && !was_done {
            self.done_at = Some(now);
        } else if !now_done && was_done {
            self.done_at = None;
        }
    }

    /// Session ID for the currently selected agent, if that agent has run
    /// before. Sessions created by other agents stay in `sessions` untouched.
    pub fn current_session_id(&self) -> Option<&str> {
        self.sessions.get(&self.agent_kind).map(String::as_str)
    }

    /// Whether forgetting `agent`'s session means killing the live tmux
    /// session: only the current agent's process is running, and re-attaching
    /// it would keep the old conversation going.
    pub fn forgetting_kills_session(&self, agent: AgentKind) -> bool {
        agent == self.agent_kind && self.sessions.contains_key(&agent)
    }

    /// Drop `agent`'s stored session so its next launch starts fresh. Callers
    /// check `forgetting_kills_session()` first and kill before forgetting.
    pub fn forget_session(&mut self, agent: AgentKind) {
        self.sessions.remove(&agent);
    }

    /// Store `session_id` as the current agent's session so its next launch
    /// resumes it.
    ///
    /// Returns `true` when the id changed. Callers should then kill any live
    /// tmux session before saving, since re-attaching it would keep a
    /// different conversation going than the one the next launch resumes.
    #[must_use]
    pub fn attach_session(&mut self, session_id: String) -> bool {
        let previous = self.sessions.insert(self.agent_kind, session_id);
        previous.as_deref() != self.current_session_id()
    }

    /// Whether a landed launch result still applies to this issue. A kind
    /// change while the launch ran means the agent started with the old
    /// kind's prompt and still needs the brief; an agent change means the
    /// switch's kill may have landed mid-detection, making the id suspect.
    pub fn accepts_launch_result(
        &self,
        launched_kind: IssueKind,
        launched_agent: AgentKind,
    ) -> bool {
        self.kind == launched_kind && self.agent_kind == launched_agent
    }

    /// Store what a launch produced, unless the kind or agent changed while it
    /// ran (see `accepts_launch_result`); `setup_ran` ignores agent changes
    /// since the setup script is agent-independent. The launch started the
    /// agent in its current role or resumed it with the brief, so none is
    /// owed any more.
    pub fn record_launch(
        &mut self,
        launched_kind: IssueKind,
        launched_agent: AgentKind,
        session_id: Option<String>,
        setup_ran: bool,
    ) {
        if setup_ran && self.kind == launched_kind {
            self.setup_ran = true;
        }
        if !self.accepts_launch_result(launched_kind, launched_agent) {
            return;
        }
        self.kind_brief_pending = false;
        if let Some(sid) = session_id {
            self.sessions.insert(launched_agent, sid);
        }
    }

    /// Record a finished archive: the worktree is gone and the issue is Done.
    /// Call once the teardown (`ops::archive_teardown`) has succeeded.
    pub fn mark_archived(&mut self, now: u64) {
        self.worktree = None;
        self.move_to_column(Column::Done, now);
    }

    /// Attach a worktree to this issue. Clears the `pruned_at` marker so the
    /// "pruned" card indicator disappears, and `setup_ran` because the setup
    /// script is scoped to a worktree — a fresh checkout (re-attach after a
    /// prune or an orchestrator round-trip) needs it to run again. Every
    /// attach path must keep these fields in sync, so the invariant lives
    /// here.
    pub fn attach_worktree(&mut self, worktree: String) {
        self.worktree = Some(worktree);
        self.pruned_at = None;
        self.setup_ran = false;
    }

    /// Migrate legacy singular fields into the new Vec fields.
    /// Called once after deserialization from old state.json format.
    ///
    /// Returns the legacy session id, if any, for the caller to attribute
    /// and file into `sessions` — the legacy field could hold another
    /// agent's id (the pre-map mismatch this map fixes, bork-147), and
    /// telling the owners apart needs the agents' on-disk transcript stores
    /// (`agent::LegacySessionStores`), which this module can't touch.
    #[must_use]
    pub fn migrate_legacy_fields(&mut self) -> Option<String> {
        let legacy_session = self.session_id.take();
        if legacy_session.is_some() {
            // A legacy id proves a launch happened before `setup_ran` existed,
            // so the one-time worktree setup must not run again. States with
            // a `sessions` map already store `setup_ran`, which can be false
            // next to a session (an attached one, or a re-attached worktree).
            self.setup_ran = true;
        }

        if self.linear_links.is_empty() {
            if let (Some(id), Some(identifier), Some(url)) = (
                self.linear_id.take(),
                self.linear_identifier.take(),
                self.linear_url.take(),
            ) {
                self.linear_links.push(LinkedLinear {
                    id,
                    identifier,
                    url,
                    imported: self.linear_imported,
                });
            }
        }
        self.linear_imported = false;

        if self.github_pr_links.is_empty() {
            if let Some(number) = self.pr_number.take() {
                self.github_pr_links.push(LinkedGithubPr {
                    number,
                    imported: self.pr_imported,
                    import_source: self.pr_import_source.take(),
                });
            }
        }
        self.pr_imported = false;

        legacy_session
    }

    /// Change the issue kind, clearing state the new kind invalidates.
    /// Crossing the orchestrator boundary keeps the agent sessions, so the
    /// same conversation goes on in its new role, and marks the issue as
    /// owing its agent a brief about that role (`kind_brief_pending`).
    /// Becoming an orchestrator unlinks a worktree nothing is left in
    /// (`worktree_clean`: no uncommitted changes, and the card has no PR);
    /// one with work in it stays with its PR links. Leaving the kind drops
    /// Linear project links and the roll-up, which only orchestrators carry.
    /// A todo card has no agent, so its report goes.
    ///
    /// Returns `true` when the orchestrator boundary was crossed. Callers
    /// should then tell a live session (`agent::deliver_kind_brief`).
    #[must_use]
    pub fn set_kind(&mut self, kind: IssueKind, worktree_clean: bool) -> bool {
        let crossed = self.crosses_orchestrator_boundary(kind);
        self.kind = kind;
        if !kind.is_agentic() {
            self.report = None;
        }
        if !crossed {
            return false;
        }
        self.kind_brief_pending = true;
        if kind == IssueKind::Orchestrator {
            if worktree_clean && !self.has_pr() {
                self.worktree = None;
            }
        } else {
            self.linear_projects.clear();
            self.rolled_up = false;
        }
        true
    }

    /// Change the selected agent, keeping every agent's stored session
    /// resumable and clearing the agent-specific model. Returns `true` when it
    /// changed; callers must then kill any live tmux session, which is still
    /// running the old agent's process.
    #[must_use]
    pub fn set_agent_kind(&mut self, kind: AgentKind) -> bool {
        let changed = kind != self.agent_kind;
        self.agent_kind = kind;
        if changed {
            self.model = None;
        }
        changed
    }

    /// Whether changing to `kind` crosses the orchestrator boundary, i.e. the
    /// agent's role changes and it has to be told. Single owner of the rule
    /// `set_kind` and its callers act on.
    pub fn crosses_orchestrator_boundary(&self, kind: IssueKind) -> bool {
        (self.kind == IssueKind::Orchestrator) != (kind == IssueKind::Orchestrator)
    }

    pub fn has_linear(&self) -> bool {
        !self.linear_links.is_empty()
    }

    pub fn has_pr(&self) -> bool {
        !self.github_pr_links.is_empty() || self.github_stack.is_some()
    }

    pub fn pr_numbers(&self) -> Vec<u32> {
        self.github_pr_links.iter().map(|l| l.number).collect()
    }

    pub fn linear_identifiers(&self) -> Vec<&str> {
        self.linear_links
            .iter()
            .map(|l| l.identifier.as_str())
            .collect()
    }

    /// The Linear ticket the issue is about: the one it was imported from,
    /// else the first one linked.
    pub fn ticket_identifier(&self) -> Option<String> {
        self.linear_links
            .iter()
            .find(|link| link.imported)
            .or(self.linear_links.first())
            .map(|link| link.identifier.to_uppercase())
    }

    pub fn is_any_pr_imported(&self) -> bool {
        self.github_pr_links.iter().any(|l| l.imported)
            || self
                .stack_review_import
                .as_ref()
                .is_some_and(|import| self.github_stack == Some(import.stack_number))
    }

    /// The PR this card was imported from. A PR attached to a card the user
    /// created is never one, however many PRs the card links.
    pub fn imported_pr_number(&self) -> Option<u32> {
        self.github_pr_links
            .iter()
            .find(|link| link.imported)
            .map(|link| link.number)
    }

    /// The rule for every imported card: it takes its source's `current`
    /// title only while it still has the title bork `gave` it, so a title
    /// the user edited stays. Returns whether the title changed.
    fn follow_source_title(&mut self, gave: Option<&str>, current: &str) -> bool {
        if self.title == current || gave != Some(self.title.as_str()) {
            return false;
        }
        self.title = current.to_string();
        true
    }

    /// Takes the current title of the PR this card was imported from, and
    /// returns whether the card's title changed. The title bork gave the
    /// card is the import baseline's, or without one (a picker import, or
    /// one from before baselines existed) the title the PR had before this
    /// poll.
    pub fn follow_imported_pr_title(&mut self, previous: Option<&str>, current: &str) -> bool {
        let baseline_title = self.pr_import_baseline.as_ref().map(|b| b.title.clone());
        let gave = baseline_title.as_deref().or(previous);
        if !self.follow_source_title(gave, current) {
            return false;
        }
        if let Some(baseline) = &mut self.pr_import_baseline {
            baseline.title = current.to_string();
        }
        true
    }

    /// Takes the current title of the Linear ticket or project this card
    /// was imported from, and returns whether the card changed and must be
    /// saved. The title bork gave the card is `linear_title`, or while that
    /// is missing the title Linear had before this poll. A card that has
    /// the current title gets it recorded, so a rename made while bork is
    /// not running is still followed.
    pub fn follow_imported_linear_title(&mut self, previous: Option<&str>, current: &str) -> bool {
        let recorded = self.linear_title.clone();
        let retitled = self.follow_source_title(recorded.as_deref().or(previous), current);
        if self.title != current || recorded.as_deref() == Some(current) {
            return retitled;
        }
        self.linear_title = Some(current.to_string());
        true
    }

    pub fn primary_pr_import_source(&self) -> Option<PrImportSource> {
        if self
            .stack_review_import
            .as_ref()
            .is_some_and(|import| self.github_stack == Some(import.stack_number))
        {
            return Some(PrImportSource::ReviewRequested);
        }
        self.github_pr_links.first().and_then(|l| l.import_source)
    }

    pub fn has_pr_number(&self, number: u32) -> bool {
        self.github_pr_links.iter().any(|l| l.number == number)
    }

    pub fn has_links(&self) -> bool {
        !self.linked_issues.is_empty()
    }

    pub fn is_linked_to(&self, id: &str) -> bool {
        self.linked_issues
            .iter()
            .any(|l| l.eq_ignore_ascii_case(id))
    }

    /// Record a link to `id` on this side only, unless it's already there.
    /// `ops::set_linked` links two live issues on both sides.
    pub fn add_link(&mut self, id: &str) {
        if !self.is_linked_to(id) {
            self.linked_issues.push(id.to_string());
        }
    }

    /// Drop the link to `id` on this side only.
    pub fn remove_link(&mut self, id: &str) {
        self.linked_issues.retain(|l| !l.eq_ignore_ascii_case(id));
    }
}

// --- GitHub status and cache types ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

impl fmt::Display for PrState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrState::Open => write!(f, "open"),
            PrState::Closed => write!(f, "closed"),
            PrState::Merged => write!(f, "merged"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChecksStatus {
    Success,
    Failure,
    Pending,
    Error,
}

/// Why GitHub's `mergeStateStatus` refuses a merge that review and checks
/// alone would allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeBlocker {
    /// `DIRTY`: the branch conflicts with its base.
    Conflicts,
    /// `BLOCKED`: a branch rule still objects, typically an unresolved
    /// conversation.
    Blocked,
    /// `BEHIND` on a base branch without a merge queue: the branch must be
    /// brought up to date before it can merge.
    Behind,
    /// `UNKNOWN`: GitHub is still computing the merge state, as it does right
    /// after every push.
    Computing,
}

/// Where an open PR stands in a merge queue, GitHub's own or Trunk's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeQueueState {
    /// Waiting its turn, or passed and about to merge.
    Queued,
    /// The queue is running checks on it.
    Testing,
    /// The queue removed it after a failed run.
    Failed,
    /// Dequeued before it merged, by a person or by the queue.
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrStatus {
    pub number: u32,
    pub title: String,
    pub url: String,
    pub author: String,
    pub state: PrState,
    pub is_draft: bool,
    pub checks: Option<ChecksStatus>,
    pub review: Option<ReviewDecision>,
    pub additions: u32,
    pub deletions: u32,
    pub head_branch: String,
    /// True when the head branch lives in a fork. Fork PRs are excluded from
    /// branch-keyed indexing since their branch names can collide with upstream.
    pub is_cross_repository: bool,
    pub merge_blocker: Option<MergeBlocker>,
    pub merge_queue: Option<MergeQueueState>,
    /// Unresolved review threads (inline comments that can be resolved).
    #[serde(default)]
    pub unresolved_threads: u32,
    /// Of `unresolved_threads`, those whose last comment is yours. Filled by
    /// a separate, cached query (`github::fill_threads_by_you`); 0 when that
    /// lookup hasn't run or failed.
    #[serde(default)]
    pub unresolved_threads_by_you: u32,
    /// GitHub's `updatedAt`, which moves on every new comment.
    #[serde(default)]
    pub updated_at: String,
}

impl PrStatus {
    /// Unresolved threads where someone else spoke last. A thread you
    /// commented on last waits on the other side, like your review comments
    /// on someone else's PR before the author replies.
    pub fn threads_awaiting_you(&self) -> u32 {
        self.unresolved_threads
            .saturating_sub(self.unresolved_threads_by_you)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubStack {
    pub number: u32,
    pub url: String,
    pub base_ref: String,
    pub open: bool,
    pub pull_requests: Vec<GithubStackPullRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubStackPullRequest {
    pub number: u32,
    pub state: PrState,
    pub is_draft: bool,
    pub head_branch: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_issue;

    // --- CLI enum names ---

    #[test]
    fn parse_value_enum_takes_names_and_aliases_ignoring_case_and_spaces() {
        assert_eq!(parse_value_enum(" In_Progress "), Ok(Column::InProgress));
        assert_eq!(parse_value_enum("review"), Ok(Column::CodeReview));
        assert_eq!(parse_value_enum("to-do"), Ok(Column::Todo));
        assert_eq!(parse_value_enum("YOLO"), Ok(AgentMode::Yolo));
        assert_eq!(parse_value_enum("non-agentic"), Ok(IssueKind::NonAgentic));
        assert_eq!(parse_value_enum("planner"), Ok(IssueKind::Orchestrator));
    }

    #[test]
    fn parse_value_enum_error_lists_the_names() {
        assert_eq!(
            parse_value_enum::<IssueKind>("robot"),
            Err("unknown value 'robot' (expected agentic, todo, orchestrator)".to_string())
        );
        assert_eq!(
            parse_value_enum::<Column>("later"),
            Err(
                "unknown value 'later' (expected todo, in-progress, code-review, done)".to_string()
            )
        );
    }

    // --- PR types ---

    #[test]
    fn test_pr_state_display() {
        assert_eq!(PrState::Open.to_string(), "open");
        assert_eq!(PrState::Closed.to_string(), "closed");
        assert_eq!(PrState::Merged.to_string(), "merged");
    }

    #[test]
    fn test_pr_state_equality() {
        assert_eq!(PrState::Open, PrState::Open);
        assert_ne!(PrState::Open, PrState::Closed);
    }

    #[test]
    fn test_checks_status_is_copy() {
        let a = ChecksStatus::Success;
        let b = a;
        assert_eq!(a, b);
    }

    #[test]
    fn test_review_decision_is_copy() {
        let a = ReviewDecision::Approved;
        let b = a;
        assert_eq!(a, b);
    }

    #[test]
    fn test_pr_status_clone() {
        let pr = PrStatus {
            number: 1,
            title: "Fix bug".into(),
            url: "https://github.com/test/repo/pull/1".into(),
            author: "testuser".into(),
            state: PrState::Open,
            is_draft: false,
            checks: Some(ChecksStatus::Success),
            review: Some(ReviewDecision::Approved),
            additions: 10,
            deletions: 5,
            head_branch: "main".into(),
            is_cross_repository: false,
            merge_blocker: None,
            merge_queue: None,
            unresolved_threads: 0,
            unresolved_threads_by_you: 0,
            updated_at: String::new(),
        };
        let cloned = pr.clone();
        assert_eq!(cloned.number, 1);
        assert_eq!(cloned.state, PrState::Open);
        assert_eq!(cloned.checks, Some(ChecksStatus::Success));
        assert_eq!(cloned.review, Some(ReviewDecision::Approved));
        assert_eq!(cloned.head_branch, "main");
    }

    // --- WorktreeStatus ---

    #[test]
    fn test_worktree_status_is_clean() {
        assert!(WorktreeStatus {
            staged: 0,
            unstaged: 0
        }
        .is_clean());
        assert!(!WorktreeStatus {
            staged: 1,
            unstaged: 0
        }
        .is_clean());
        assert!(!WorktreeStatus {
            staged: 0,
            unstaged: 1
        }
        .is_clean());
    }

    // --- Column navigation ---

    #[test]
    fn column_next_from_todo() {
        assert_eq!(Column::Todo.next(), Some(Column::InProgress));
    }

    #[test]
    fn column_next_from_done_is_none() {
        assert_eq!(Column::Done.next(), None);
    }

    #[test]
    fn column_prev_from_todo_is_none() {
        assert_eq!(Column::Todo.prev(), None);
    }

    #[test]
    fn column_prev_from_done() {
        assert_eq!(Column::Done.prev(), Some(Column::CodeReview));
    }

    #[test]
    fn column_roundtrip_index() {
        for col in Column::ALL {
            assert_eq!(Column::from_index(col.index()), Some(col));
        }
    }

    #[test]
    fn column_from_index_out_of_range() {
        assert_eq!(Column::from_index(4), None);
        assert_eq!(Column::from_index(99), None);
    }

    // --- IssueKind ---

    #[test]
    fn issue_kind_is_agentic() {
        assert!(IssueKind::Agentic.is_agentic());
        assert!(IssueKind::Orchestrator.is_agentic());
        assert!(!IssueKind::NonAgentic.is_agentic());
    }

    #[test]
    fn issue_kind_display() {
        assert_eq!(IssueKind::Agentic.to_string(), "Agentic");
        assert_eq!(IssueKind::NonAgentic.to_string(), "Todo");
        assert_eq!(IssueKind::Orchestrator.to_string(), "Orchestrator");
    }

    #[test]
    fn issue_kind_orchestrator_serde_roundtrip() {
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.kind = IssueKind::Orchestrator;
        let json = serde_json::to_string(&issue).unwrap();
        let back: Issue = serde_json::from_str(&json).unwrap();
        assert_eq!(back.kind, IssueKind::Orchestrator);
    }

    #[test]
    fn issue_without_kind_defaults_to_agentic() {
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Todo",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null
        }"#;
        let issue: Issue = serde_json::from_str(json).unwrap();
        assert_eq!(issue.kind, IssueKind::Agentic);
    }

    fn issue_with_session_state(kind: IssueKind) -> Issue {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.kind = kind;
        issue.worktree = Some("bork-1-fix-bug".into());
        issue.sessions.insert(issue.agent_kind, "ses_abc".into());
        issue.github_pr_links.push(LinkedGithubPr {
            number: 42,
            imported: false,
            import_source: None,
        });
        issue
    }

    #[test]
    fn becoming_an_orchestrator_keeps_the_session_and_owes_a_brief() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        assert!(issue.set_kind(IssueKind::Orchestrator, false));
        assert_eq!(issue.kind, IssueKind::Orchestrator);
        assert_eq!(issue.current_session_id(), Some("ses_abc"));
        assert!(issue.kind_brief_pending);
    }

    #[test]
    fn becoming_an_orchestrator_keeps_a_dirty_worktree_and_its_prs() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        let _ = issue.set_kind(IssueKind::Orchestrator, false);
        assert_eq!(issue.worktree, Some("bork-1-fix-bug".into()));
        assert_eq!(issue.github_pr_links.len(), 1);
    }

    #[test]
    fn becoming_an_orchestrator_keeps_a_clean_worktree_that_has_a_pr() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        let _ = issue.set_kind(IssueKind::Orchestrator, true);
        assert_eq!(issue.worktree, Some("bork-1-fix-bug".into()));
        assert_eq!(issue.github_pr_links.len(), 1);
    }

    #[test]
    fn becoming_an_orchestrator_unlinks_a_clean_worktree_without_a_pr() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        issue.github_pr_links.clear();
        let _ = issue.set_kind(IssueKind::Orchestrator, true);
        assert!(issue.worktree.is_none());
    }

    #[test]
    fn leaving_orchestrator_keeps_the_session_and_owes_a_brief() {
        let mut issue = issue_with_session_state(IssueKind::Orchestrator);
        assert!(issue.set_kind(IssueKind::Agentic, true));
        assert_eq!(issue.current_session_id(), Some("ses_abc"));
        assert!(issue.kind_brief_pending);
        assert_eq!(issue.worktree, Some("bork-1-fix-bug".into()));
        assert_eq!(issue.github_pr_links.len(), 1);
    }

    #[test]
    fn only_becoming_a_todo_drops_the_report() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        issue.report = Some(IssueReport {
            outcome: ReportOutcome::Blocked,
            text: "Need the key".into(),
            at: 5,
        });
        let _ = issue.set_kind(IssueKind::Orchestrator, false);
        assert!(issue.report.is_some());
        let _ = issue.set_kind(IssueKind::NonAgentic, false);
        assert_eq!(issue.report, None);
    }

    #[test]
    fn set_kind_from_orchestrator_clears_the_roll_up() {
        let mut issue = issue_with_session_state(IssueKind::Orchestrator);
        issue.rolled_up = true;
        let _ = issue.set_kind(IssueKind::Agentic, false);
        assert!(!issue.rolled_up);
    }

    #[test]
    fn set_kind_between_agentic_and_todo_keeps_state() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        assert!(!issue.set_kind(IssueKind::NonAgentic, true));
        assert_eq!(issue.worktree, Some("bork-1-fix-bug".into()));
        assert_eq!(issue.current_session_id(), Some("ses_abc"));
        assert_eq!(issue.github_pr_links.len(), 1);
        assert!(!issue.kind_brief_pending);
    }

    #[test]
    fn a_launch_settles_the_owed_brief_unless_the_kind_changed_meanwhile() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        let agent = issue.agent_kind;
        let _ = issue.set_kind(IssueKind::Orchestrator, false);

        issue.record_launch(IssueKind::Agentic, agent, None, false);
        assert!(issue.kind_brief_pending);

        issue.record_launch(IssueKind::Orchestrator, agent, None, false);
        assert!(!issue.kind_brief_pending);
    }

    #[test]
    fn set_agent_kind_reports_change_and_keeps_sessions() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        let original_agent = issue.agent_kind;
        assert!(!issue.set_agent_kind(original_agent));
        assert!(issue.set_agent_kind(AgentKind::Codex));
        assert_eq!(issue.agent_kind, AgentKind::Codex);
        assert_eq!(
            issue.sessions.get(&original_agent).map(String::as_str),
            Some("ses_abc")
        );
    }

    #[test]
    fn attaching_a_new_session_asks_to_kill_the_live_one() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        assert!(issue.attach_session("ses_new".into()));

        let mut fresh = test_issue("bork-2", Column::InProgress);
        // A live session without a recorded id is still a different conversation.
        assert!(fresh.attach_session("ses_new".into()));
    }

    #[test]
    fn attaching_the_stored_session_keeps_the_live_one() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        assert!(!issue.attach_session("ses_abc".into()));
    }

    #[test]
    fn attach_session_replaces_only_the_current_agents_session() {
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        issue.sessions.insert(AgentKind::Pi, "pi-1".into());
        assert!(issue.attach_session("ses_new".into()));
        assert_eq!(issue.current_session_id(), Some("ses_new"));
        assert_eq!(
            issue.sessions.get(&AgentKind::Pi).map(String::as_str),
            Some("pi-1")
        );
    }

    #[test]
    fn attach_worktree_resets_setup_for_fresh_checkout() {
        // A re-attached worktree is a fresh checkout: the setup script must
        // run again even though a session was recorded in the old one.
        let mut issue = issue_with_session_state(IssueKind::Agentic);
        issue.setup_ran = true;
        issue.pruned_at = Some(123);
        issue.attach_worktree("bork-1-redo".into());
        assert!(!issue.setup_ran);
        assert!(issue.pruned_at.is_none());
        assert_eq!(issue.worktree.as_deref(), Some("bork-1-redo"));
    }

    #[test]
    fn set_kind_same_kind_is_noop() {
        let mut issue = issue_with_session_state(IssueKind::Orchestrator);
        assert!(!issue.set_kind(IssueKind::Orchestrator, true));
        assert_eq!(issue.worktree, Some("bork-1-fix-bug".into()));
        assert_eq!(issue.current_session_id(), Some("ses_abc"));
    }

    // --- Issue session_name ---

    #[test]
    fn session_name_uses_project_name_and_lowercases_id() {
        let issue = test_issue("BORK-3", Column::Todo);
        assert_eq!(issue.session_name("bork"), "bork-bork-3");
        assert_eq!(issue.session_name("myapp"), "myapp-bork-3");
    }

    // --- Shared done_at invariant (move_to_column / build) ---

    #[test]
    fn move_to_column_stamps_done_at_on_first_done_entry() {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.move_to_column(Column::Done, 1700000000);
        assert_eq!(issue.column, Column::Done);
        assert_eq!(issue.done_at, Some(1700000000));
    }

    #[test]
    fn move_to_column_clears_done_at_on_leaving_done() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = Some(1700000000);
        issue.move_to_column(Column::Todo, 1700009999);
        assert_eq!(issue.column, Column::Todo);
        assert_eq!(issue.done_at, None);
    }

    #[test]
    fn move_to_column_keeps_done_at_when_staying_in_done() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = Some(1700000000);
        // Re-entering Done must not re-stamp the original completion time.
        issue.move_to_column(Column::Done, 1700009999);
        assert_eq!(issue.done_at, Some(1700000000));
    }

    #[test]
    fn move_to_column_non_done_leaves_done_at_none() {
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.move_to_column(Column::InProgress, 1700000000);
        assert_eq!(issue.done_at, None);
    }

    #[test]
    fn mark_archived_drops_the_worktree_and_moves_to_done() {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.worktree = Some("bork-1-fix".into());

        issue.mark_archived(1700000000);

        assert_eq!(issue.worktree, None);
        assert_eq!(issue.column, Column::Done);
        assert_eq!(issue.done_at, Some(1700000000));
    }

    fn draft(column: Column, prompt: Option<&str>) -> IssueDraft {
        IssueDraft {
            id: "bork-1".to_string(),
            title: "Draft".to_string(),
            column,
            agent_kind: AgentKind::OpenCode,
            kind: IssueKind::Agentic,
            agent_mode: AgentMode::Plan,
            prompt: prompt.map(str::to_string),
            model: None,
        }
    }

    #[test]
    fn build_stamps_done_at_for_done_column_creation() {
        let issue = Issue::build(draft(Column::Done, None), 1700000000);
        assert_eq!(issue.done_at, Some(1700000000));
    }

    #[test]
    fn build_leaves_done_at_none_for_non_done_creation() {
        let issue = Issue::build(draft(Column::Todo, Some("prompt")), 1700000000);
        assert_eq!(issue.done_at, None);
        assert_eq!(issue.prompt, Some("prompt".to_string()));
        assert_eq!(issue.kind, IssueKind::Agentic);
    }

    // --- Issue serialization with done_at ---

    #[test]
    fn issue_serializes_done_at_when_set() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = Some(1700000000);
        let json = serde_json::to_string(&issue).unwrap();
        assert!(json.contains("\"done_at\":1700000000"));
    }

    #[test]
    fn issue_deserializes_without_done_at_defaults_to_none() {
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Todo",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null
        }"#;
        let issue: Issue = serde_json::from_str(json).unwrap();
        assert_eq!(issue.done_at, None);
        assert_eq!(issue.model, None);
    }

    #[test]
    fn model_roundtrips_and_is_omitted_when_unset() {
        let issue = Issue::new("bork-1", "Test", Column::Todo, AgentKind::Claude);
        assert!(!serde_json::to_string(&issue).unwrap().contains("model"));
        let issue = Issue {
            model: Some("sonnet".into()),
            ..issue
        };
        let json = serde_json::to_string(&issue).unwrap();
        let back: Issue = serde_json::from_str(&json).unwrap();
        assert_eq!(back.model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn issue_deserializes_with_done_at() {
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Done",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null,
            "done_at": 1700000000
        }"#;
        let issue: Issue = serde_json::from_str(json).unwrap();
        assert_eq!(issue.done_at, Some(1700000000));
    }

    #[test]
    fn issue_deserializes_without_pruned_at_defaults_to_none() {
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Todo",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null
        }"#;
        let issue: Issue = serde_json::from_str(json).unwrap();
        assert_eq!(issue.pruned_at, None);
    }

    #[test]
    fn issue_roundtrips_pruned_at() {
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.pruned_at = Some(1_700_000_000);
        let json = serde_json::to_string(&issue).unwrap();
        assert!(json.contains("\"pruned_at\":1700000000"));
        let roundtrip: Issue = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip.pruned_at, Some(1_700_000_000));
    }

    #[test]
    fn column_deserializes_planning_alias_as_todo() {
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Planning",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null
        }"#;
        let issue: Issue = serde_json::from_str(json).unwrap();
        assert_eq!(issue.column, Column::Todo);
    }

    #[test]
    fn issue_ignores_unknown_fields_from_old_state() {
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Todo",
            "branch": null,
            "worktree": "main",
            "tmux_session": null,
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "agent_status": "Stopped",
            "prompt": null,
            "github_pr_number": 42,
            "github_pr_url": "https://example.com",
            "github_pr_title": "Some PR",
            "linear_state": "In Progress",
            "linear_branch": "feature/x"
        }"#;
        let issue: Issue = serde_json::from_str(json).unwrap();
        assert_eq!(issue.id, "bork-1");
    }

    // --- AgentMode ---

    #[test]
    fn agent_mode_toggle_cycles_plan_build() {
        assert_eq!(AgentMode::Plan.toggle(), AgentMode::Build);
        assert_eq!(AgentMode::Build.toggle(), AgentMode::Plan);
    }

    #[test]
    fn agent_mode_toggle_yolo_returns_to_plan() {
        // Yolo falls back to Plan via toggle (OpenCode path)
        assert_eq!(AgentMode::Yolo.toggle(), AgentMode::Plan);
    }

    #[test]
    fn agent_mode_next_for_yolo_agents_full_cycle() {
        assert_eq!(AgentMode::Plan.next_for_yolo_agents(), AgentMode::Build);
        assert_eq!(AgentMode::Build.next_for_yolo_agents(), AgentMode::Yolo);
        assert_eq!(AgentMode::Yolo.next_for_yolo_agents(), AgentMode::Plan);
    }

    #[test]
    fn agent_mode_display() {
        assert_eq!(AgentMode::Plan.to_string(), "plan");
        assert_eq!(AgentMode::Build.to_string(), "build");
        assert_eq!(AgentMode::Yolo.to_string(), "yolo");
    }

    // --- AgentKind ---

    #[test]
    fn agent_kind_parse_and_display_pi() {
        assert_eq!(AgentKind::parse("pi"), Some(AgentKind::Pi));
        assert_eq!(AgentKind::parse("PI"), Some(AgentKind::Pi));
        assert_eq!(AgentKind::Pi.to_string(), "pi");
        assert_eq!(AgentKind::Pi.command(), "pi");
    }

    #[test]
    fn agent_kind_pi_has_no_modes() {
        assert!(!AgentKind::Pi.has_modes());
        assert!(AgentKind::OpenCode.has_modes());
        assert!(AgentKind::Claude.has_modes());
        assert!(AgentKind::Codex.has_modes());
    }

    #[test]
    fn agent_kind_all_includes_pi() {
        assert!(AgentKind::ALL.contains(&AgentKind::Pi));
        assert_eq!(AgentKind::ALL.len(), 5);
    }

    #[test]
    fn agent_kind_parse_cursor_accepts_aliases() {
        assert_eq!(AgentKind::parse("cursor"), Some(AgentKind::Cursor));
        assert_eq!(AgentKind::parse("CURSOR"), Some(AgentKind::Cursor));
        assert_eq!(AgentKind::parse("cursor-agent"), Some(AgentKind::Cursor));
        assert_eq!(AgentKind::parse("cursor_agent"), Some(AgentKind::Cursor));
    }

    #[test]
    fn agent_kind_cursor_binary_and_display_differ() {
        // The registry sources both: the binary is cursor-agent, but the
        // config/display token is cursor.
        assert_eq!(AgentKind::Cursor.command(), "cursor-agent");
        assert_eq!(AgentKind::Cursor.to_string(), "cursor");
    }

    #[test]
    fn agent_kind_all_includes_cursor() {
        assert!(AgentKind::ALL.contains(&AgentKind::Cursor));
        assert!(AgentKind::Cursor.has_modes());
    }

    // --- Issue sessions ---

    #[test]
    fn issue_deserializes_without_sessions_defaults_to_empty() {
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Todo",
            "worktree": "main",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null
        }"#;
        let issue: Issue = serde_json::from_str(json).unwrap();
        assert!(issue.sessions.is_empty());
        assert_eq!(issue.current_session_id(), None);
    }

    #[test]
    fn issue_serializes_and_deserializes_sessions() {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue
            .sessions
            .insert(AgentKind::OpenCode, "ses_abc123xyz".to_string());
        let json = serde_json::to_string(&issue).unwrap();
        // On-disk shape: a map keyed by agent variant name.
        assert!(json.contains(r#""sessions":{"OpenCode":"ses_abc123xyz"}"#));
        let roundtrip: Issue = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip.sessions, issue.sessions);
    }

    #[test]
    fn migration_yields_legacy_session_id_for_attribution() {
        // Keying is the caller's job (agent::LegacySessionStores); types
        // only surrenders the id, marks the launch, and clears the field.
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Todo",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null,
            "session_id": "ses_legacy"
        }"#;
        let mut issue: Issue = serde_json::from_str(json).unwrap();
        let legacy = issue.migrate_legacy_fields();
        assert_eq!(legacy.as_deref(), Some("ses_legacy"));
        assert_eq!(issue.session_id, None);
        // A legacy id proves a launch happened, so setup must not re-run.
        assert!(issue.setup_ran);
        // Legacy field never serializes back out.
        let out = serde_json::to_string(&issue).unwrap();
        assert!(!out.contains("\"session_id\""));
    }

    #[test]
    fn migration_keeps_a_stored_setup_ran_false_next_to_sessions() {
        // An attached session or a re-attached worktree has a session but no
        // setup run yet in this worktree; loading must not mark it as run.
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Todo",
            "agent_kind": "Claude",
            "agent_mode": "Plan",
            "prompt": null,
            "worktree": "bork-1-fresh",
            "sessions": {"Claude": "uuid-attached"},
            "setup_ran": false
        }"#;
        let mut issue: Issue = serde_json::from_str(json).unwrap();
        assert_eq!(issue.migrate_legacy_fields(), None);
        assert!(!issue.setup_ran);
    }

    // --- AgentStatus ---

    #[test]
    fn test_agent_status_symbol() {
        assert_eq!(AgentStatus::Stopped.symbol(), "◌");
        assert_eq!(AgentStatus::Idle.symbol(), "○");
        assert_eq!(AgentStatus::Busy.symbol(), "●");
        assert_eq!(AgentStatus::WaitingInput.symbol(), "◈");
        assert_eq!(AgentStatus::Error.symbol(), "✗");
    }

    #[test]
    fn test_agent_mode_toggle() {
        assert_eq!(AgentMode::Plan.toggle(), AgentMode::Build);
        assert_eq!(AgentMode::Build.toggle(), AgentMode::Plan);
    }

    #[test]
    fn github_imported_alias_deserializes_as_pr_imported() {
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Todo",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null,
            "github_imported": true
        }"#;
        let issue: Issue = serde_json::from_str(json).unwrap();
        assert!(issue.pr_imported);
    }

    #[test]
    fn migrate_legacy_linear_fields() {
        let json = r#"{
            "id": "vil-123",
            "title": "Fix auth",
            "column": "Todo",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null,
            "linear_id": "uuid-abc",
            "linear_identifier": "VIL-123",
            "linear_url": "https://linear.app/issue/VIL-123",
            "linear_imported": true
        }"#;
        let mut issue: Issue = serde_json::from_str(json).unwrap();
        let _ = issue.migrate_legacy_fields();
        assert_eq!(issue.linear_links.len(), 1);
        assert_eq!(issue.linear_links[0].id, "uuid-abc");
        assert_eq!(issue.linear_links[0].identifier, "VIL-123");
        assert!(issue.linear_links[0].imported);
    }

    #[test]
    fn migrate_legacy_pr_fields() {
        let json = r#"{
            "id": "bork-1",
            "title": "Fix bug",
            "column": "CodeReview",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null,
            "pr_number": 42,
            "pr_imported": true,
            "pr_import_source": "Authored"
        }"#;
        let mut issue: Issue = serde_json::from_str(json).unwrap();
        let _ = issue.migrate_legacy_fields();
        assert_eq!(issue.github_pr_links.len(), 1);
        assert_eq!(issue.github_pr_links[0].number, 42);
        assert!(issue.github_pr_links[0].imported);
        assert_eq!(
            issue.github_pr_links[0].import_source,
            Some(PrImportSource::Authored)
        );
    }

    #[test]
    fn migrate_does_not_overwrite_new_fields() {
        let json = r#"{
            "id": "bork-1",
            "title": "Test",
            "column": "Todo",
            "agent_kind": "OpenCode",
            "agent_mode": "Plan",
            "prompt": null,
            "linear_links": [{"id": "uuid-1", "identifier": "VIL-1", "url": "https://a"}],
            "linear_id": "uuid-2",
            "linear_identifier": "VIL-2",
            "linear_url": "https://b"
        }"#;
        let mut issue: Issue = serde_json::from_str(json).unwrap();
        let _ = issue.migrate_legacy_fields();
        assert_eq!(issue.linear_links.len(), 1);
        assert_eq!(issue.linear_links[0].identifier, "VIL-1");
    }

    #[test]
    fn new_format_serializes_without_legacy_fields() {
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.linear_links.push(LinkedLinear {
            id: "uuid".into(),
            identifier: "VIL-1".into(),
            url: "https://a".into(),
            imported: false,
        });
        issue.github_pr_links.push(LinkedGithubPr {
            number: 42,
            imported: false,
            import_source: None,
        });
        let json = serde_json::to_string(&issue).unwrap();
        assert!(json.contains("\"linear_links\""));
        assert!(json.contains("\"github_pr_links\""));
        assert!(!json.contains("\"linear_id\""));
        assert!(!json.contains("\"pr_number\""));
    }
}
