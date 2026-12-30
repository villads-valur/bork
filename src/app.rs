use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

/// Minimum on-screen time for the busy spinner. Holds the spinner visible
/// for this long after the last in-flight action finishes so very fast
/// actions don't appear as a single-frame flash.
const BUSY_MIN_VISIBLE: Duration = Duration::from_millis(250);

/// How long a status-bar message stays up by default.
const MESSAGE_TTL: Duration = Duration::from_secs(3);

/// Maximum Done-TTL auto-kill attempts per session before giving up. A tmux
/// session that refuses to die is re-reported by the poller every ~2s; without
/// this cap the cleanup loop would spawn a kill thread indefinitely.
const MAX_CLEANUP_ATTEMPTS: u32 = 5;
/// How long a Busy agent may go without a hook before its card says the
/// status is unknown. Tool calls report as they start and end, so only a
/// single very long run, or a turn that ended without a stop event, gets
/// here.
const BUSY_UNKNOWN_AFTER_SECS: u64 = 30 * 60;

use crate::attention::Attention;
use crate::config::{AppConfig, AppState, DEFAULT_REVIEW_PROMPT};
use crate::event_hooks::HookSnapshots;
use crate::external::git::PollClass;
use crate::external::linear::{LinearIssue, LinearPollResult, LinearProject};
use crate::prune::{PruneAction, PruneCandidate};
use crate::text::count_of;
use crate::types::{
    AgentKind, AgentStatus, AgentStatusInfo, ChecksStatus, Column, DeletedIssue, GithubStack,
    Issue, IssueKind, LinkedGithubPr, LinkedLinear, MergeBlocker, PrImportBaseline, PrImportSource,
    PrState, PrStatus, ReviewDecision, WorktreeStatus,
};
use crate::undo::UndoEntry;
use crate::worktree::ForceRequired;

pub type ProjectId = PathBuf;

/// Names one session launch. Issue ids are only unique within a project.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LaunchKey {
    pub project_id: ProjectId,
    pub issue_id: String,
}

impl LaunchKey {
    pub fn new(project_id: &ProjectId, issue_id: &str) -> Self {
        LaunchKey {
            project_id: project_id.clone(),
            issue_id: issue_id.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    Running {
        popup_title: String,
        /// Show the session once it's up (Open, not Start).
        open_popup: bool,
    },
    /// The session was killed while launching (kill, delete, archive, done
    /// TTL). The result is discarded when it lands: the setup may have been
    /// cut short and a detected session id belongs to a dead pane.
    Invalidated,
}

use crate::clock::unix_now;

/// Order-independent fingerprint of a collection: hash each item on its own and
/// XOR the results, so iteration order (e.g. `HashMap` traversal) doesn't affect
/// the output. Used as a cheap cache key for render-path memoization. XOR is
/// safe against cancellation here because callers fingerprint over unique keys
/// (issue ids, session names), so no two per-item hashes collide.
fn xor_fingerprint<T: Hash>(items: impl Iterator<Item = T>) -> u64 {
    items.fold(0u64, |acc, item| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        item.hash(&mut hasher);
        acc ^ hasher.finish()
    })
}

/// Which key map applies. Derived from the open overlay (`App::input_mode`),
/// never stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    Confirm,
    Dialog,
    Search,
    LinearPicker,
    StackDetails,
    LinkPicker,
    Help,
    DebugInspector,
    Sidebar,
    SidebarRename,
    PruneDialog,
}

/// The board cursor: the selected column and the row each column was left
/// on. The column is a real `Column`, so it always has a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardCursor {
    pub column: Column,
    /// One row per column, indexed by `Column::index`.
    pub rows: [usize; 4],
}

impl Default for BoardCursor {
    fn default() -> Self {
        Self {
            column: Column::Todo,
            rows: [0; 4],
        }
    }
}

impl BoardCursor {
    /// The row in the selected column.
    pub fn row(&self) -> usize {
        self.rows[self.column.index()]
    }

    fn row_mut(&mut self) -> &mut usize {
        &mut self.rows[self.column.index()]
    }

    fn place(&mut self, column: Column, row: usize) {
        self.column = column;
        *self.row_mut() = row;
    }
}

/// A reply an idle agent left since you last looked at its session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreadReply<'a> {
    /// How long ago the turn ended, once a session poll has given a clock.
    pub age_secs: Option<u64>,
    /// The question the reply ends on, if it asks one.
    pub question: Option<&'a str>,
}

#[derive(Default)]
pub struct LiveState {
    pub active_sessions: HashSet<String>,
    pub agent_statuses: HashMap<String, AgentStatusInfo>,
    /// When you last looked at each live session, in seconds since the
    /// epoch (`Project::apply_sessions_seen`). Kept in memory only.
    pub session_seen: HashMap<String, u64>,
    /// When each live session was created, in seconds since the epoch. A
    /// status file older than its session was left by an earlier one. Empty
    /// under Rex and until the first session poll.
    pub session_created: HashMap<String, u64>,
    /// Live sessions whose agent exited, leaving the pane at its shell.
    pub exited_sessions: HashSet<String>,
    /// When the sessions were last polled, in seconds since the epoch: the
    /// clock a Busy status is aged against. 0 until the first poll.
    pub polled_at: u64,
    pub listening_ports: HashMap<String, Vec<u16>>,
    pub worktree_statuses: HashMap<String, WorktreeStatus>,
    pub worktree_branches: HashMap<String, String>,
    pub pr_statuses: HashMap<String, PrStatus>,
    pub pr_statuses_by_number: HashMap<u32, PrStatus>,
    pub github_stacks: Vec<GithubStack>,
    pub stacks_available: bool,
    pub frozen_worktree_statuses: HashMap<String, WorktreeStatus>,
    pub frozen_worktree_branches: HashMap<String, String>,
    /// Branches from a hidden project's background poll. While set they
    /// replace `worktree_branches` for attention (`resolved_worktree`,
    /// `branch_for`), but never drive worktree assignment or stale cleanup.
    /// Reset to `None` once the project's full workers take over.
    pub background_branches: Option<HashMap<String, String>>,
    pub linear_issues: Vec<LinearIssue>,
    pub linear_projects: Vec<LinearProject>,
    /// Error from the latest Linear poll, cleared by the next success. The
    /// lists above keep the last good data, so this explains why they're
    /// empty or stale.
    pub linear_error: Option<String>,
    pub user_prs: Vec<PrStatus>,
    pub review_requested_prs: Vec<PrStatus>,
    pub review_stacks: Option<HashMap<u32, Option<u32>>>,
    /// Open PRs where your latest review requests changes.
    pub changes_requested_prs: Vec<u32>,
    /// Stack members whose stack card is blocked by an existing card; imported individually.
    pub review_stack_fallback: HashSet<u32>,
    pub github_user: Option<String>,
    pub tuicr_drafts: crate::external::tuicr::DraftComments,
    /// Main checkout's position behind `origin/<base_branch>`, from the git
    /// poll. `None` until known (or when the remote branch does not exist).
    pub base_sync: Option<crate::external::git::BaseSync>,
    pub git_poll_done: bool,
    pub pr_poll_done: bool,
    /// The PR worker finished a poll cycle since startup, so PR states are
    /// GitHub's now and not the cache from the last session.
    pub pr_poll_fresh: bool,
    pub pr_loading_more: bool,
    pub pr_refreshing: bool,
    pub gh_missing: bool,
    pub stacks_unsupported: bool,
    pub github_error: Option<String>,
    pub authored_prs_ready: Option<bool>,
    pub review_prs_ready: Option<bool>,
    pub stack_errors: HashMap<u32, String>,
    /// Done-TTL auto-kill attempts per session name. Ephemeral (never
    /// persisted): the tmux poller re-reports a session that refused to die
    /// every ~2s, so without a cap the cleanup loop would spawn a kill thread
    /// forever. Cleared when the session finally disappears.
    pub cleanup_attempts: HashMap<String, u32>,
}

/// Work produced by one tick of `Project::drive_session_cleanup`, applied by
/// the caller which owns the `App`-level launch state and the action channel.
#[derive(Default)]
pub struct SessionCleanupPlan {
    pub needs_redraw: bool,
    /// Session names to terminate in background threads this tick.
    pub kill_sessions: Vec<String>,
    /// Issue ids whose in-flight launch should be invalidated (their session
    /// was killed mid-detection).
    pub invalidate_issue_ids: Vec<String>,
    /// One entry per session that hit the attempt cap this tick.
    pub give_up_messages: Vec<String>,
}

impl LiveState {
    pub fn github_fetching(&self) -> bool {
        !self.gh_missing && (self.pr_refreshing || self.pr_loading_more)
    }

    pub fn github_loading(&self) -> bool {
        !self.pr_poll_done || self.pr_refreshing || self.pr_loading_more
    }

    pub fn missing_github_status(&self) -> &'static str {
        if self.github_loading() {
            "loading..."
        } else if self.github_error.is_some() {
            "unavailable"
        } else {
            "not found"
        }
    }

    pub fn has_github_prs(&self) -> bool {
        !self.pr_statuses.is_empty()
            || !self.user_prs.is_empty()
            || !self.review_requested_prs.is_empty()
    }
}

pub struct Project {
    /// Canonicalized project root, computed once at construction. `id()` is
    /// called in per-frame render paths, so it must not hit the filesystem.
    id: ProjectId,
    /// Sidebar label from the global registry. See `display_name`.
    pub label: Option<String>,
    pub issues: Vec<Issue>,
    pub config: AppConfig,
    pub available_agents: Vec<AgentKind>,
    pub cursor: BoardCursor,
    pub marked_issues: HashSet<String>,
    /// Which cards the board shows. Applied in `issues_in_column`.
    pub filter: BoardFilter,
    /// How each card looked at the last hook check, see `collect_hook_runs`.
    pub hook_snapshots: HookSnapshots,
    pub github_available: bool,
    pub live: LiveState,
    save: SaveState,
    pub base_issues: Vec<Issue>,
    /// Deleted issues that can still be restored (persisted in state.json).
    pub deleted_issues: Vec<DeletedIssue>,
    pub base_deleted_issues: Vec<DeletedIssue>,
    pub last_state_mtime: Option<SystemTime>,
    /// Unix timestamp of the last completed prune, persisted in state.json.
    pub last_prune_at: Option<u64>,
    /// Most recent time we ran the auto-prune threshold check for this
    /// project. Ephemeral; throttles both the check and its toast.
    pub last_auto_prune_check: Option<Instant>,
    pub last_config_mtime: Option<SystemTime>,
    /// `(old id, new id)` of the last card a merge renumbered, until the
    /// status bar has said so (`App::report_renumbered_issue`).
    pub renumbered_issue: Option<(String, String)>,
    /// Per-frame render caches keyed on cheap fingerprints of their inputs.
    /// Populated lazily by read-only query methods and invalidated implicitly
    /// when the fingerprint changes, so they never need explicit invalidation
    /// from mutation paths. See `RenderCache`.
    render_cache: RefCell<RenderCache>,
}

/// Whether `Project::cards_in` narrows the cards by the board search.
#[derive(Clone, Copy)]
enum Search {
    Applied,
    /// Only for placing the cursor on a card the user just added.
    Ignored,
}

/// Memoized results for hot read-only queries used by the render path. Each
/// entry stores the fingerprint of the inputs it was computed from; a lookup is
/// a hit only when the current fingerprint matches. Interior mutability keeps
/// the owning query methods `&self`.
#[derive(Default)]
struct RenderCache {
    /// `has_listening_ports`: (fingerprint of the `listening_ports` map, result).
    listening_ports: Option<(u64, bool)>,
    /// `linked_component`: (fingerprint of the link graph, anchor, component).
    linked_component: Option<(u64, String, HashSet<String>)>,
    /// `with_rolled_up_groups`: (fingerprint of links, kinds and roll-ups, groups).
    rolled_up_groups: Option<(u64, crate::ops::RolledUpGroups)>,
}

impl Project {
    pub fn new(config: AppConfig, state: AppState) -> Self {
        // Compile-time coverage guard: forces a build error when `AppState`
        // grows a field, so a new persisted field can't be silently ignored
        // when loading state into a Project. Wire it in below before renaming
        // its binding here.
        let AppState {
            mut issues,
            last_prune_at,
            deleted_issues,
        } = state;
        let now = unix_now();
        for issue in &mut issues {
            if issue.column == Column::Done && issue.done_at.is_none() {
                issue.done_at = Some(now);
            }
        }
        let base_issues = issues.clone();
        let last_state_mtime = crate::config::state_mtime(&config.project_root);
        let id = std::fs::canonicalize(&config.project_root)
            .unwrap_or_else(|_| config.project_root.clone());
        let last_config_mtime = crate::config::config_mtime(&config.project_root);
        let mut project = Project {
            id,
            label: None,
            issues,
            config,
            available_agents: Vec::new(),
            cursor: BoardCursor::default(),
            marked_issues: HashSet::new(),
            filter: BoardFilter::default(),
            hook_snapshots: HookSnapshots::default(),
            github_available: false,
            live: LiveState::default(),
            save: SaveState::Saved,
            base_issues,
            last_state_mtime,
            last_prune_at,
            base_deleted_issues: deleted_issues.clone(),
            deleted_issues,
            last_auto_prune_check: None,
            last_config_mtime,
            renumbered_issue: None,
            render_cache: RefCell::new(RenderCache::default()),
        };
        project.refresh_available_agents();
        project
    }

    /// Pick up config edits, including agent preferences, without a restart.
    pub fn reload_config(&mut self) {
        self.config = crate::config::load_config_from(&self.config.project_root);
        self.refresh_available_agents();
        self.last_config_mtime = crate::config::config_mtime(&self.config.project_root);
    }

    pub fn id(&self) -> ProjectId {
        self.id.clone()
    }

    /// Shown in the sidebar, header and lane titles. Issue IDs and tmux
    /// sessions always use `config.project_name`.
    pub fn display_name(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.config.project_name)
    }

    fn refresh_available_agents(&mut self) {
        let selection = crate::agent_config::resolve_agent_selection(&self.config);
        self.available_agents = selection.available;
        let Some(default_agent) = selection.default_agent else {
            return;
        };
        let Some(index) = self
            .available_agents
            .iter()
            .position(|kind| *kind == default_agent)
        else {
            return;
        };
        if index > 0 {
            let kind = self.available_agents.remove(index);
            self.available_agents.insert(0, kind);
        }
    }

    pub fn default_agent(&self) -> AgentKind {
        if self.available_agents.contains(&self.config.agent_kind) {
            return self.config.agent_kind;
        }
        self.available_agents
            .first()
            .copied()
            .unwrap_or(self.config.agent_kind)
    }

    /// Blank card with this project's default agent and mode, for cards bork
    /// creates without a dialog (imports). `Issue::new` alone means plan mode.
    pub fn new_issue(
        &self,
        id: impl Into<String>,
        title: impl Into<String>,
        column: Column,
    ) -> Issue {
        let agent_kind = self.default_agent();
        Issue {
            agent_mode: crate::ops::default_agent_mode(&self.config, agent_kind),
            ..Issue::new(id, title, column, agent_kind)
        }
    }

    /// A failed save stays failed: its warning and retry time hold until a
    /// save works.
    pub fn mark_dirty(&mut self) {
        if !self.is_dirty() {
            self.save = SaveState::Dirty;
        }
    }

    pub fn mark_saved(&mut self) {
        self.save = SaveState::Saved;
    }

    pub fn mark_save_failed(&mut self, warning: String, retry_at: Instant) {
        self.save = SaveState::Failed { warning, retry_at };
    }

    /// Whether the board has changes that aren't in state.json.
    pub fn is_dirty(&self) -> bool {
        !matches!(self.save, SaveState::Saved)
    }

    pub fn save_due(&self, now: Instant) -> bool {
        match &self.save {
            SaveState::Saved => false,
            SaveState::Dirty => true,
            SaveState::Failed { retry_at, .. } => now >= *retry_at,
        }
    }

    pub fn save_warning(&self) -> Option<&str> {
        match &self.save {
            SaveState::Failed { warning, .. } => Some(warning),
            SaveState::Saved | SaveState::Dirty => None,
        }
    }

    /// Add a card the user just created or imported: put it on the board,
    /// move the cursor to it (the last row of its column) and mark the state
    /// dirty. The cursor stays put when the link or needs-you filter hides the
    /// column's cards. A search doesn't hold it back: the cursor goes to the
    /// card's column even when the search hides the card, so the card is
    /// selected once the search is cleared. Cards added in the background
    /// (auto-imports, merges) push to `issues` directly, so they don't move
    /// the cursor.
    pub fn add_issue(&mut self, issue: Issue) {
        let column = issue.column;
        self.issues.push(issue);
        let count = self.cards_in(column, Search::Ignored).len();
        if count > 0 {
            self.cursor.place(column, count - 1);
            self.clamp_row_in(column);
        }
        self.mark_dirty();
    }

    /// Whether a card was created here since the last save, so its id isn't
    /// final yet (see `renumber_new_issues_taken_in`).
    pub fn has_unsaved_new_issue(&self) -> bool {
        if !self.is_dirty() {
            return false;
        }
        let saved: HashSet<&str> = self.base_issues.iter().map(|i| i.id.as_str()).collect();
        self.issues.iter().any(|i| !saved.contains(i.id.as_str()))
    }

    pub fn to_state(&self) -> AppState {
        let state = AppState {
            issues: self.issues.clone(),
            last_prune_at: self.last_prune_at,
            deleted_issues: self.deleted_issues.clone(),
        };
        // Compile-time coverage guard: forces a build error when `AppState`
        // grows a field, so a new persisted field can't be silently dropped
        // here. Add it to the literal above before renaming its binding.
        let AppState {
            issues: _,
            last_prune_at: _,
            deleted_issues: _,
        } = &state;
        state
    }

    pub fn update_base_snapshot(&mut self) {
        self.base_issues = self.issues.clone();
        self.base_deleted_issues = self.deleted_issues.clone();
        self.last_state_mtime = crate::config::state_mtime(&self.config.project_root);
    }

    /// Merge state.json into memory when another writer changed it since we
    /// last read or wrote it. An unreadable file is skipped, like the poll.
    pub fn merge_external_state_if_changed(&mut self) {
        let current_mtime = crate::config::state_mtime(&self.config.project_root);
        if current_mtime == self.last_state_mtime {
            return;
        }
        if let Some(file_state) = crate::config::try_load_state(&self.config.project_root) {
            self.merge_external_state(file_state);
            self.last_state_mtime = current_mtime;
        }
    }

    /// Merge the board another command saved into this one. The cursor
    /// stays on its card, also when cards arrive above it or it is
    /// renumbered: the next key must act on the card the user was on.
    pub fn merge_external_state(&mut self, file_state: AppState) {
        let selected = self.selected_issue().map(|issue| issue.id.clone());
        let renumbered = self.merge_state(file_state);
        let selected = selected.map(|id| {
            let renumbered_to = renumbered.iter().find(|(old_id, _)| *old_id == id);
            renumbered_to.map_or(id, |(_, new_id)| new_id.clone())
        });
        self.select_in_column(selected.as_deref());
    }

    /// Returns the `(old id, new id)` of the cards it renumbered.
    fn merge_state(&mut self, file_state: AppState) -> Vec<(String, String)> {
        // Timestamps only move forward, so the later value wins regardless
        // of whether it came from memory or an external writer.
        self.last_prune_at = self.last_prune_at.max(file_state.last_prune_at);
        let file_issues = file_state.issues;
        let file_deleted = file_state.deleted_issues;

        if !self.is_dirty() {
            // No local changes pending, safe to fully replace
            self.issues = file_issues.clone();
            self.base_issues = file_issues;
            self.deleted_issues = file_deleted.clone();
            self.base_deleted_issues = file_deleted;
            self.clear_stale_link_filter();
            self.clear_stale_marks();
            return Vec::new();
        }

        let renumbered = self.renumber_new_issues_taken_in(&file_issues, &file_deleted);

        // 3-way merge: base (last known disk state) vs memory vs file
        let file_ids: HashSet<&str> = file_issues.iter().map(|i| i.id.as_str()).collect();
        let base_ids: HashSet<&str> = self.base_issues.iter().map(|i| i.id.as_str()).collect();
        let memory_ids: HashSet<String> = self.issues.iter().map(|i| i.id.clone()).collect();

        // Remove issues that were deleted externally. One missing from both
        // base and file was added here (created, or restored by undo) and stays.
        self.issues
            .retain(|i| file_ids.contains(i.id.as_str()) || !base_ids.contains(i.id.as_str()));

        // Add issues that were created externally. One in base but gone from
        // memory was deleted here, and that delete wins.
        for file_issue in &file_issues {
            if !memory_ids.contains(&file_issue.id) && !base_ids.contains(file_issue.id.as_str()) {
                self.issues.push(file_issue.clone());
            }
        }

        // Field-level merge for issues present in both memory and file.
        // Indexed by ID to avoid an O(issues^2) scan per merge.
        let file_by_id: HashMap<&str, &Issue> =
            file_issues.iter().map(|i| (i.id.as_str(), i)).collect();
        let base_by_id: HashMap<&str, &Issue> = self
            .base_issues
            .iter()
            .map(|i| (i.id.as_str(), i))
            .collect();
        for issue in &mut self.issues {
            let Some(file_issue) = file_by_id.get(issue.id.as_str()).copied() else {
                continue;
            };
            let Some(base_issue) = base_by_id.get(issue.id.as_str()).copied() else {
                // No base means this issue was added after last snapshot; keep memory version
                continue;
            };
            merge_issue_fields(issue, base_issue, file_issue);
        }

        self.deleted_issues = merge_deleted_issues(
            &self.deleted_issues,
            &self.base_deleted_issues,
            &file_deleted,
        );
        self.base_issues = file_issues;
        self.base_deleted_issues = file_deleted;
        self.clear_stale_link_filter();
        self.clear_stale_marks();
        renumbered
    }

    /// A card created here and one another command created since the last
    /// read can get the same id, because both took the next free number.
    /// They are two cards, so the one here (not saved yet, so nothing outside
    /// this process knows its id) moves to the next number free on both
    /// boards. Runs before the rest of the merge, while memory still differs
    /// from base only by what was done here.
    ///
    /// Only ids the allocator hands out count: the same Linear identifier on
    /// both sides is the same ticket imported twice. An id in the base
    /// deleted list was restored here, not created.
    fn renumber_new_issues_taken_in(
        &mut self,
        file_issues: &[Issue],
        file_deleted: &[DeletedIssue],
    ) -> Vec<(String, String)> {
        let project_name = self.config.project_name.clone();
        let ids = |issues: &[Issue], deleted: &[DeletedIssue]| -> HashSet<String> {
            issues
                .iter()
                .chain(deleted.iter().map(|entry| &entry.issue))
                .map(|issue| issue.id.clone())
                .collect()
        };
        let base_ids = ids(&self.base_issues, &self.base_deleted_issues);
        let created_here: Vec<String> = self
            .issues
            .iter()
            .map(|issue| &issue.id)
            .filter(|id| !base_ids.contains(*id))
            .filter(|id| crate::ops::allocated_number(id, &project_name).is_some())
            .cloned()
            .collect();
        if created_here.is_empty() {
            return Vec::new();
        }
        let file_ids = ids(file_issues, file_deleted);
        let used = ids(&self.issues, &self.deleted_issues);
        let taken = created_here.into_iter().filter(|id| file_ids.contains(id));
        let mut renumbered = Vec::new();
        for (offset, old_id) in taken.enumerate() {
            let new_id = crate::ops::next_issue_id_past(
                used.iter().chain(&file_ids).map(String::as_str),
                &project_name,
                offset as u32,
            );
            self.renumber_issue(&old_id, &new_id);
            renumbered.push((old_id, new_id));
        }
        if let Some(last) = renumbered.last() {
            self.renumbered_issue = Some(last.clone());
        }
        renumbered
    }

    fn renumber_issue(&mut self, old_id: &str, new_id: &str) {
        for issue in &mut self.issues {
            if issue.id == old_id {
                issue.id = new_id.to_string();
            }
            for linked in &mut issue.linked_issues {
                if crate::ops::same_issue_id(linked, old_id) {
                    *linked = new_id.to_string();
                }
            }
        }
        if self.marked_issues.remove(&crate::ops::issue_id_key(old_id)) {
            self.marked_issues.insert(crate::ops::issue_id_key(new_id));
        }
        if let Some(anchor) = &mut self.filter.linked_to {
            if crate::ops::same_issue_id(anchor, old_id) {
                *anchor = new_id.to_string();
            }
        }
    }

    /// Drop the link filter when its anchor issue no longer exists (e.g. it was
    /// deleted via the CLI while the filter was active), so the board doesn't
    /// get stuck showing nothing.
    pub(crate) fn clear_stale_link_filter(&mut self) {
        let stale = self.filter.linked_to.as_deref().is_some_and(|anchor| {
            !self
                .issues
                .iter()
                .any(|i| i.id.eq_ignore_ascii_case(anchor))
        });
        if stale {
            self.filter.linked_to = None;
        }
    }

    fn clear_stale_marks(&mut self) {
        let ids: HashSet<String> = self.issues.iter().map(|i| i.id.to_lowercase()).collect();
        self.marked_issues.retain(|id| ids.contains(id));
    }

    /// The cards the board shows in `column`, top to bottom, each with its
    /// index in `issues`. This is the only place the board filter is
    /// applied, so everything that reads cards through it (the drawn board,
    /// the cursor, counts, moves) agrees on what is visible.
    pub fn issues_in_column(&self, column: Column) -> Vec<(usize, &Issue)> {
        self.cards_in(column, Search::Applied)
    }

    fn cards_in(&self, column: Column, search: Search) -> Vec<(usize, &Issue)> {
        let needle = match search {
            Search::Applied => self.filter.query().to_lowercase(),
            Search::Ignored => String::new(),
        };
        let matches: Vec<(usize, &Issue)> = self
            .issues
            .iter()
            .enumerate()
            .filter(|(_, issue)| {
                issue.column == column && (needle.is_empty() || self.matches_search(issue, &needle))
            })
            .filter(|(_, issue)| !self.filter.needs_you || self.needs_you(issue))
            .collect();
        let matches = match self.filter.linked_to.as_deref() {
            // Resolve the component once (cached) instead of per-issue, then filter.
            Some(anchor) => self.with_linked_component(anchor, |component| {
                matches
                    .into_iter()
                    .filter(|(_, issue)| component.contains(&issue.id.to_lowercase()))
                    .collect()
            }),
            None => matches,
        };
        let searching = !needle.is_empty();
        if self.shows_rolled_up(searching) || !self.issues.iter().any(|issue| issue.rolled_up) {
            return matches;
        }
        self.with_rolled_up_groups(|groups| {
            matches
                .into_iter()
                .filter(|(_, issue)| {
                    let id = issue.id.to_lowercase();
                    !groups.values().any(|hidden| hidden.contains(&id))
                })
                .collect()
        })
    }

    /// Memoized like `with_linked_component`, for the same reason.
    fn with_rolled_up_groups<T>(&self, f: impl FnOnce(&crate::ops::RolledUpGroups) -> T) -> T {
        let fingerprint = self.link_graph_fingerprint()
            ^ xor_fingerprint(self.issues.iter().map(|issue| {
                (
                    &issue.id,
                    issue.kind == IssueKind::Orchestrator,
                    issue.rolled_up,
                )
            }));
        {
            let cache = self.render_cache.borrow();
            if let Some((cached_fp, groups)) = cache.rolled_up_groups.as_ref() {
                if *cached_fp == fingerprint {
                    return f(groups);
                }
            }
        }
        let groups = crate::ops::rolled_up_groups(&self.issues);
        let result = f(&groups);
        self.render_cache.borrow_mut().rolled_up_groups = Some((fingerprint, groups));
        result
    }

    /// For a rolled-up orchestrator card: how many issues it hides and how
    /// many of those need you. `None` when it hides nothing.
    pub fn roll_up_summary(&self, issue: &Issue) -> Option<(usize, usize)> {
        if !issue.rolled_up {
            return None;
        }
        self.with_rolled_up_groups(|groups| {
            let hidden = groups
                .get(&issue.id.to_lowercase())
                .filter(|hidden| !hidden.is_empty())?;
            let need_you = self
                .issues
                .iter()
                .filter(|other| hidden.contains(&other.id.to_lowercase()) && self.needs_you(other))
                .count();
            Some((hidden.len(), need_you))
        })
    }

    /// Returns the status message to show.
    pub fn toggle_roll_up(&mut self) -> Result<String, &'static str> {
        let Some(index) = self.selected_issue_index() else {
            return Err("No issue selected");
        };
        let issue = &self.issues[index];
        if issue.kind != IssueKind::Orchestrator {
            return Err("Only orchestrators can roll up their linked issues");
        }
        let id = issue.id.clone();
        let group = crate::ops::rolled_up_group(&self.issues, issue);
        if issue.rolled_up {
            self.keep_selected_issue(|project| project.issues[index].rolled_up = false);
            self.mark_dirty();
            let still_hiding = self.with_rolled_up_groups(|groups| {
                groups
                    .iter()
                    .filter(|(_, hidden)| !hidden.is_disjoint(&group))
                    .map(|(orchestrator, _)| orchestrator.clone())
                    .min()
            });
            return Ok(match still_hiding {
                Some(other) => {
                    format!("{other} still hides issues linked to {id}, z on it to show")
                }
                None => format!("Showing issues linked to {id}"),
            });
        }
        if group.is_empty() {
            return Err("No linked issues to roll up");
        }
        self.keep_selected_issue(|project| {
            project.issues[index].rolled_up = true;
            project.drop_marks_hidden_by_roll_up();
        });
        self.mark_dirty();
        Ok(format!(
            "Rolled up {} linked under {id}, z to show",
            group.len()
        ))
    }

    fn shows_rolled_up(&self, searching: bool) -> bool {
        searching || self.filter.linked_to.is_some() || self.filter.needs_you
    }

    /// A mark on a card you can't see would still get bulk actions.
    pub fn drop_marks_hidden_by_roll_up(&mut self) {
        let searching = !self.filter.query().is_empty();
        if self.marked_issues.is_empty() || self.shows_rolled_up(searching) {
            return;
        }
        let hidden: HashSet<String> =
            self.with_rolled_up_groups(|groups| groups.values().flatten().cloned().collect());
        self.marked_issues.retain(|id| !hidden.contains(id));
    }

    /// Connected component of the link graph containing `anchor` (BFS over
    /// `linked_issues`). Returns lowercased ids, including the anchor itself.
    pub fn linked_component(&self, anchor: &str) -> HashSet<String> {
        self.with_linked_component(anchor, |component| component.clone())
    }

    /// Runs `f` with the (memoized) linked component for `anchor`, avoiding a
    /// clone on the hot path. `issues_in_column` is called for every column of
    /// every swimlane per frame (and from many action sites), and each call
    /// otherwise rebuilds a `HashMap` with a lowercased `String` per issue. The
    /// component is cached against a fingerprint of the link graph plus the
    /// anchor, so it is computed at most once per underlying change.
    fn with_linked_component<T>(&self, anchor: &str, f: impl FnOnce(&HashSet<String>) -> T) -> T {
        let fingerprint = self.link_graph_fingerprint();
        {
            let cache = self.render_cache.borrow();
            if let Some((cached_fp, cached_anchor, component)) = cache.linked_component.as_ref() {
                if *cached_fp == fingerprint && cached_anchor == anchor {
                    return f(component);
                }
            }
        }
        let component = crate::ops::linked_component(&self.issues, anchor);
        let result = f(&component);
        self.render_cache.borrow_mut().linked_component =
            Some((fingerprint, anchor.to_string(), component));
        result
    }

    /// Fingerprint of the link graph (`id` + `linked_issues` per issue). Cheap
    /// enough to recompute per frame and only changes when links or the issue
    /// set change, at which point the cached component is recomputed.
    fn link_graph_fingerprint(&self) -> u64 {
        xor_fingerprint(self.issues.iter().map(|i| (&i.id, &i.linked_issues)))
    }

    /// Whether a card matches a search. `needle` is the lowercased search,
    /// looked for anywhere in the card's title, id, Linear identifiers, PR
    /// numbers (`#12`), stack (`stack #12` and its PRs' numbers), branch and
    /// PR title.
    fn matches_search(&self, issue: &Issue, needle: &str) -> bool {
        issue.title.to_lowercase().contains(needle)
            || issue.id.to_lowercase().contains(needle)
            || issue
                .linear_links
                .iter()
                .any(|l| l.identifier.to_lowercase().contains(needle))
            || issue
                .github_pr_links
                .iter()
                .any(|link| format!("#{}", link.number).contains(needle))
            || issue
                .github_stack
                .is_some_and(|number| format!("stack #{number}").contains(needle))
            || self.attached_stack(issue).is_some_and(|stack| {
                stack
                    .pull_requests
                    .iter()
                    .any(|pr| format!("#{}", pr.number).contains(needle))
            })
            || self
                .branch_for(issue)
                .is_some_and(|b| b.to_lowercase().contains(needle))
            || self
                .pr_for(issue)
                .is_some_and(|pr| pr.title.to_lowercase().contains(needle))
    }

    pub fn selected_issue(&self) -> Option<&Issue> {
        let items = self.issues_in_column(self.cursor.column);
        items.get(self.cursor.row()).map(|(_, issue)| *issue)
    }

    pub fn selected_issue_index(&self) -> Option<usize> {
        let items = self.issues_in_column(self.cursor.column);
        items.get(self.cursor.row()).map(|(idx, _)| *idx)
    }

    pub fn move_selection_up(&mut self) {
        let row = self.cursor.row_mut();
        if *row > 0 {
            *row -= 1;
        }
    }

    pub fn move_selection_down(&mut self) {
        let count = self.column_count(self.cursor.column);
        let row = self.cursor.row_mut();
        if count > 0 && *row < count - 1 {
            *row += 1;
        }
    }

    pub fn jump_column_left(&mut self) {
        if let Some(column) = self.cursor.column.prev() {
            self.cursor.column = column;
            self.clamp_row();
        }
    }

    pub fn jump_column_right(&mut self) {
        let next = self
            .cursor
            .column
            .next()
            .filter(|column| *column != Column::Done || !self.filter.done_collapsed());
        if let Some(column) = next {
            self.cursor.column = column;
            self.clamp_row();
        }
    }

    fn column_count(&self, column: Column) -> usize {
        self.issues_in_column(column).len()
    }

    pub fn scroll_to_top(&mut self) {
        *self.cursor.row_mut() = 0;
    }

    pub fn scroll_to_bottom(&mut self) {
        let count = self.column_count(self.cursor.column);
        if count > 0 {
            *self.cursor.row_mut() = count - 1;
        }
    }

    pub fn toggle_mark(&mut self) -> Option<usize> {
        let issue_id = self.selected_issue()?.id.to_lowercase();
        if !self.marked_issues.insert(issue_id.clone()) {
            self.marked_issues.remove(&issue_id);
        }
        Some(self.marked_issues.len())
    }

    pub fn mark_linked_component(&mut self) -> Option<usize> {
        let issue_id = self.selected_issue()?.id.clone();
        for linked_id in self.linked_component(&issue_id) {
            self.marked_issues.insert(linked_id);
        }
        self.drop_marks_hidden_by_roll_up();
        Some(self.marked_issues.len())
    }

    pub fn clear_marks(&mut self) {
        self.marked_issues.clear();
    }

    pub(crate) fn marked_issue_indices(&self) -> Vec<usize> {
        self.issues
            .iter()
            .enumerate()
            .filter(|(_, issue)| self.marked_issues.contains(&issue.id.to_lowercase()))
            .map(|(idx, _)| idx)
            .collect()
    }

    /// Issues an action applies to: every marked issue, or else the one under
    /// the cursor.
    pub(crate) fn target_issues(&self) -> Vec<&Issue> {
        if self.marked_issues.is_empty() {
            return self.selected_issue().into_iter().collect();
        }
        self.marked_issue_indices()
            .into_iter()
            .map(|idx| &self.issues[idx])
            .collect()
    }

    pub fn move_issue_right(&mut self) -> usize {
        if !self.marked_issues.is_empty() {
            return self.move_marked(|column| column.next());
        }
        self.move_selected(|column| column.next())
    }

    pub fn move_issue_left(&mut self) -> usize {
        if !self.marked_issues.is_empty() {
            return self.move_marked(|column| column.prev());
        }
        self.move_selected(|column| column.prev())
    }

    pub fn move_to_done(&mut self) -> usize {
        if !self.marked_issues.is_empty() {
            return self.move_marked(|_| Some(Column::Done));
        }
        self.move_selected(|_| Some(Column::Done))
    }

    pub fn move_to_todo(&mut self) -> usize {
        if !self.marked_issues.is_empty() {
            return self.move_marked(|_| Some(Column::Todo));
        }
        self.move_selected(|_| Some(Column::Todo))
    }

    /// Move the selected issue to the column produced by `target`. Returns the
    /// number of issues moved (0 or 1).
    fn move_selected(&mut self, target: impl Fn(Column) -> Option<Column>) -> usize {
        let Some(idx) = self.selected_issue_index() else {
            return 0;
        };
        let Some(target) = target(self.issues[idx].column) else {
            return 0;
        };
        self.move_issue_to_column(idx, target);
        1
    }

    /// Move every marked issue to the column produced by `target`, skipping any
    /// that have no valid target. Clears the marks afterward and returns the
    /// number of issues actually moved.
    fn move_marked(&mut self, target: impl Fn(Column) -> Option<Column>) -> usize {
        let mut moved = 0;
        for idx in self.marked_issue_indices() {
            let column = self.issues[idx].column;
            let Some(target) = target(column).filter(|t| *t != column) else {
                continue;
            };
            self.move_issue_to_column(idx, target);
            moved += 1;
        }
        self.clear_marks();
        self.clamp_all_rows();
        moved
    }

    pub fn move_issue_up(&mut self) {
        self.reorder_issue(-1);
    }

    pub fn move_issue_down(&mut self) {
        self.reorder_issue(1);
    }

    fn reorder_issue(&mut self, direction: isize) {
        let items = self.issues_in_column(self.cursor.column);
        let row = self.cursor.row();
        if row >= items.len() {
            return;
        }
        let Some(target_row) = row.checked_add_signed(direction) else {
            return;
        };
        if target_row >= items.len() {
            return;
        }
        let (a, b) = (items[row].0, items[target_row].0);
        self.issues.swap(a, b);
        *self.cursor.row_mut() = target_row;
    }

    /// Move an issue back to `from` and restore its `done_at`, but only if it
    /// is still in `expected` (the column a previous move left it in).
    /// Returns false when the issue is gone or has moved since.
    pub(crate) fn restore_column(
        &mut self,
        issue_id: &str,
        expected: Column,
        from: Column,
        done_at: Option<u64>,
    ) -> bool {
        let Some(idx) = self
            .issues
            .iter()
            .position(|issue| issue.id.eq_ignore_ascii_case(issue_id))
        else {
            return false;
        };
        if self.issues[idx].column != expected {
            return false;
        }
        self.move_issue_to_column(idx, from);
        self.issues[idx].done_at = done_at;
        true
    }

    fn move_issue_to_column(&mut self, idx: usize, target: Column) {
        let issue = &mut self.issues[idx];
        if issue.column == target {
            return;
        }
        let was_done = issue.column == Column::Done;
        let wt = issue.worktree.clone();

        // `done_at` upkeep is the shared domain invariant (also used by the
        // CLI `ops` path). The worktree git-status freeze/unfreeze below is a
        // TUI-only display concern (the CLI has no live git cache), so it
        // stays here rather than in the shared method.
        issue.move_to_column(target, unix_now());

        if target == Column::Done {
            if let Some(w) = wt {
                self.freeze_worktree_status(&w);
            }
        } else if was_done {
            if let Some(w) = wt {
                self.unfreeze_worktree_status(&w);
            }
        }
    }

    pub fn is_session_alive(&self, session_name: &str) -> bool {
        self.live.active_sessions.contains(session_name)
    }

    pub fn resolved_agent_status(&self, issue: &Issue) -> AgentStatus {
        let session_name = issue.session_name(&self.config.project_name);
        let live = &self.live;

        if !live.active_sessions.contains(&session_name) {
            return AgentStatus::Stopped;
        }
        // The pane is back at its shell, so whatever the agent last
        // reported is over.
        if live.exited_sessions.contains(&session_name) {
            return AgentStatus::Exited;
        }

        if let Some(info) = self.reported_status(&session_name) {
            // Claude hooks older than bork 0ad6424 wrote these after you'd
            // already answered (and on every idle reminder), without an
            // activity. Agents keep the hooks they started with, so such
            // files linger; only the current hooks name the open prompt.
            let legacy_waiting = matches!(
                info.status,
                AgentStatus::WaitingInput | AgentStatus::WaitingApproval
            ) && info.activity.as_deref().is_none_or(str::is_empty);
            if legacy_waiting {
                return AgentStatus::Idle;
            }
            if self.quiet_busy_secs(&session_name, info).is_some() {
                return AgentStatus::Unknown;
            }
            return info.status;
        }

        // A live session that hasn't reported. Where the session's age is
        // known and the agent has status hooks, that is unknown, not idle.
        let reports = crate::external::agent::provider(issue.agent_kind).reports_status();
        if live.session_created.contains_key(&session_name) && reports {
            return AgentStatus::Unknown;
        }
        AgentStatus::Idle
    }

    /// What the session's agent last reported. A status written before the
    /// session existed was left by an earlier session with the same name.
    fn reported_status(&self, session_name: &str) -> Option<&AgentStatusInfo> {
        let created = self.live.session_created.get(session_name).copied();
        self.live
            .agent_statuses
            .get(session_name)
            .filter(|info| created.is_none_or(|created| info.updated_at / 1000 >= created))
    }

    /// How long a Busy agent has gone without a hook, once that is too long
    /// to take its word for it: it may be on a long run, or its turn ended
    /// without a stop event. Only where the session poll gives session
    /// facts: Rex reports a status once, when it changes, so a long turn is
    /// silent there.
    fn quiet_busy_secs(&self, session_name: &str, info: &AgentStatusInfo) -> Option<u64> {
        if info.status != AgentStatus::Busy || !self.live.session_created.contains_key(session_name)
        {
            return None;
        }
        let quiet = self.live.polled_at.saturating_sub(info.updated_at / 1000);
        (quiet >= BUSY_UNKNOWN_AFTER_SECS).then_some(quiet)
    }

    /// How many seconds ago the card's agent last said it was busy, when
    /// that is too long to take its word for it.
    pub fn agent_quiet_for(&self, issue: &Issue) -> Option<u64> {
        if self.resolved_agent_status(issue) != AgentStatus::Unknown {
            return None;
        }
        let session_name = issue.session_name(&self.config.project_name);
        let info = self.reported_status(&session_name)?;
        self.quiet_busy_secs(&session_name, info)
    }

    pub fn resolved_activity<'a>(&'a self, issue: &'a Issue) -> Option<&'a str> {
        let session_name = issue.session_name(&self.config.project_name);
        self.live
            .agent_statuses
            .get(&session_name)
            .and_then(|info| info.activity.as_deref())
    }

    pub fn listening_ports_for(&self, issue: &Issue) -> Option<&Vec<u16>> {
        let session_name = issue.session_name(&self.config.project_name);
        self.live.listening_ports.get(&session_name)
    }

    /// True when any issue in this project has a tmux session listening on a port
    /// (i.e. a dev env is running). Mirrors the per-card 🔌 condition.
    ///
    /// Called once per project per redraw from the sidebar and is O(all issues)
    /// with a `session_name` allocation per issue, so the result is memoized
    /// against a fingerprint of the `listening_ports` map. The map only changes
    /// on the port poll delta (every 10s), so between polls this is a cache hit.
    pub fn has_listening_ports(&self) -> bool {
        let fingerprint = self.listening_ports_fingerprint();
        if let Some((cached_fp, result)) = self.render_cache.borrow().listening_ports {
            if cached_fp == fingerprint {
                return result;
            }
        }
        let result = self.issues.iter().any(|issue| {
            self.listening_ports_for(issue)
                .is_some_and(|ports| !ports.is_empty())
        });
        self.render_cache.borrow_mut().listening_ports = Some((fingerprint, result));
        result
    }

    /// Order-independent fingerprint of the `listening_ports` map. The map is
    /// bounded by the number of live sessions (small), so hashing it per frame
    /// is far cheaper than the full `has_listening_ports` scan it guards.
    fn listening_ports_fingerprint(&self) -> u64 {
        xor_fingerprint(self.live.listening_ports.iter())
    }

    /// Finds a worktree directory by dash-bounded substring match of the issue ID.
    /// Shortest match wins (e.g. `bork-1` preferred over `bork-1-extended`).
    pub(crate) fn detect_worktree(&self, issue: &Issue) -> Option<String> {
        let live = &self.live;
        let all_keys = live
            .worktree_branches
            .keys()
            .chain(live.frozen_worktree_branches.keys());
        match_worktree(&issue.id, all_keys).map(|s| s.to_string())
    }

    pub fn auto_assign_worktrees(&mut self) -> bool {
        let assignments: Vec<(usize, String)> = (0..self.issues.len())
            .filter(|&i| {
                self.issues[i].worktree.is_none() && self.issues[i].kind != IssueKind::Orchestrator
            })
            .filter_map(|i| self.detect_worktree(&self.issues[i]).map(|wt| (i, wt)))
            .collect();

        if assignments.is_empty() {
            return false;
        }

        for (i, wt) in assignments {
            self.issues[i].attach_worktree(wt.clone());
            if self.issues[i].column == Column::Done {
                self.freeze_worktree_status(&wt);
            }
        }
        true
    }

    pub fn clear_stale_worktrees(&mut self) -> bool {
        let live = &self.live;
        let live_branches = &live.worktree_branches;
        let frozen_branches = &live.frozen_worktree_branches;
        let stale: Vec<usize> = self
            .issues
            .iter()
            .enumerate()
            .filter_map(|(i, issue)| {
                let wt = issue.worktree.as_ref()?;
                let exists = live_branches.contains_key(wt) || frozen_branches.contains_key(wt);
                if !exists {
                    Some(i)
                } else {
                    None
                }
            })
            .collect();

        if stale.is_empty() {
            return false;
        }

        for i in stale {
            self.issues[i].worktree = None;
        }
        true
    }

    pub fn worktree_status_for(&self, issue: &Issue) -> Option<&WorktreeStatus> {
        let wt = issue.worktree.as_deref()?;
        let live = &self.live;
        if issue.column == Column::Done {
            if let Some(frozen) = live.frozen_worktree_statuses.get(wt) {
                return Some(frozen);
            }
        }
        live.worktree_statuses.get(wt)
    }

    /// The issue's worktree, or for a hidden project a matching directory
    /// from its background poll: a read-only stand-in for
    /// `auto_assign_worktrees`, which only runs once the project is shown.
    fn resolved_worktree<'a>(&'a self, issue: &'a Issue) -> Option<&'a str> {
        if let Some(wt) = issue.worktree.as_deref() {
            return Some(wt);
        }
        if issue.kind == IssueKind::Orchestrator {
            return None;
        }
        let branches = self.live.background_branches.as_ref()?;
        match_worktree(&issue.id, branches.keys())
    }

    pub fn branch_for(&self, issue: &Issue) -> Option<&str> {
        let live = &self.live;
        if let Some(wt) = self.resolved_worktree(issue) {
            if issue.column == Column::Done {
                if let Some(frozen) = live.frozen_worktree_branches.get(wt) {
                    return Some(frozen.as_str());
                }
            }
            let branches = live
                .background_branches
                .as_ref()
                .unwrap_or(&live.worktree_branches);
            if let Some(branch) = branches.get(wt) {
                return Some(branch.as_str());
            }
        }

        for link in &issue.github_pr_links {
            if let Some(pr) = live
                .user_prs
                .iter()
                .chain(live.review_requested_prs.iter())
                .find(|p| p.number == link.number)
            {
                // Fork PR branches don't exist locally, so skip them.
                if pr.is_cross_repository {
                    continue;
                }
                return Some(pr.head_branch.as_str());
            }
        }

        None
    }

    /// PR numbers `o` opens for `issue`: the open PRs of its stack, its linked
    /// PRs, or the PR detected for its branch.
    pub fn open_pr_numbers(&self, issue: &Issue) -> Result<Vec<u32>, &'static str> {
        if issue.github_stack.is_some() {
            return self.stack_open_numbers(issue);
        }
        if !issue.github_pr_links.is_empty() {
            return Ok(issue.pr_numbers());
        }
        self.pr_for(issue)
            .map(|pr| vec![pr.number])
            .ok_or("No PR found for this issue")
    }

    /// Why a card needs its owner right now, or `None` when it can wait. A
    /// blocked agent outranks its PR: the agent has stopped until you answer.
    /// Derived on every read from data the pollers already carry, so there is
    /// nothing to persist or invalidate. Done cards never need you, even with
    /// an open PR.
    pub fn attention_for(&self, issue: &Issue) -> Option<Attention> {
        if issue.column == Column::Done {
            return None;
        }
        self.agent_attention(issue)
            .or_else(|| self.pr_attention(issue))
    }

    /// Comments waiting on you are an extra reason on top of `attention_for`,
    /// so they count even when the card has another attention state.
    pub fn needs_you(&self, issue: &Issue) -> bool {
        self.attention_for(issue)
            .is_some_and(|attention| attention.needs_you())
            || self.comments_awaiting_you(issue) > 0
    }

    pub fn attention_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|issue| self.needs_you(issue))
            .count()
    }

    fn agent_attention(&self, issue: &Issue) -> Option<Attention> {
        match self.resolved_agent_status(issue) {
            AgentStatus::WaitingInput => Some(Attention::AgentQuestion),
            AgentStatus::WaitingPermission | AgentStatus::WaitingApproval => {
                Some(Attention::AgentApproval)
            }
            AgentStatus::Error => Some(Attention::AgentError),
            _ => None,
        }
    }

    /// Only the owner's own open, non-draft PRs. A review-requested card
    /// waiting for its first review is the board's ordinary workload.
    pub(crate) fn pr_attention(&self, issue: &Issue) -> Option<Attention> {
        let pr = self.pr_for(issue)?;
        let mine = self.live.user_prs.iter().any(|own| own.number == pr.number);
        if pr.state != PrState::Open || pr.is_draft || !mine {
            return None;
        }

        // While the queue holds the PR, its checks and merge-state describe
        // the queue's work, not the owner's. Trunk's own check is part of the
        // rollup, so a failed queue run would otherwise read as failing CI.
        if let Some(state) = pr.merge_queue {
            return Some(Attention::Queue(state));
        }

        let changes_requested = pr.review == Some(ReviewDecision::ChangesRequested);
        let checks_failing = matches!(pr.checks, Some(ChecksStatus::Failure | ChecksStatus::Error));
        match (checks_failing, changes_requested) {
            (true, true) => return Some(Attention::ChecksAndChanges),
            (true, false) => return Some(Attention::ChecksFailing),
            (false, true) => return Some(Attention::ChangesRequested),
            (false, false) => {}
        }

        // Actions does not run pull_request workflows on a conflicting PR, so
        // its checks can stay pending until the rebase.
        if pr.merge_blocker == Some(MergeBlocker::Conflicts) {
            return Some(Attention::NeedsRebase);
        }

        // A null review decision means the repo requires no review.
        // REVIEW_REQUIRED stays quiet: that PR waits on reviewers.
        let approved = matches!(pr.review, Some(ReviewDecision::Approved) | None);
        let green = matches!(pr.checks, Some(ChecksStatus::Success) | None);
        if !approved || !green {
            return None;
        }

        match pr.merge_blocker {
            Some(MergeBlocker::Conflicts) => Some(Attention::NeedsRebase),
            Some(MergeBlocker::Blocked) => Some(Attention::Blocked),
            Some(MergeBlocker::Behind) => Some(Attention::NeedsUpdate),
            Some(MergeBlocker::Computing) => None,
            None => Some(Attention::ReadyToMerge),
        }
    }

    /// Browser URL for a Linear link. Links attached from the CLI
    /// (`bork issue start --linear`, `bork integration attach-linear`) carry
    /// only the identifier, so fall back to the polled issue, then to the
    /// workspace prefix of any Linear URL this project already knows.
    pub fn linear_url(&self, link: &LinkedLinear) -> Option<String> {
        if !link.url.is_empty() {
            return Some(link.url.clone());
        }
        let polled = self
            .live
            .linear_issues
            .iter()
            .find(|polled| polled.identifier.eq_ignore_ascii_case(&link.identifier));
        if let Some(polled) = polled {
            return Some(polled.url.clone());
        }
        let known_urls = self
            .live
            .linear_issues
            .iter()
            .map(|polled| polled.url.as_str())
            .chain(
                self.issues
                    .iter()
                    .flat_map(|issue| &issue.linear_links)
                    .map(|known| known.url.as_str()),
            );
        known_urls
            .filter_map(|url| url.split_once("/issue/"))
            .map(|(workspace, _)| format!("{workspace}/issue/{}", link.identifier))
            .next()
    }

    pub fn pr_for(&self, issue: &Issue) -> Option<&PrStatus> {
        issue
            .github_pr_links
            .iter()
            .find_map(|link| self.pr_by_number(link.number))
            .or_else(|| {
                self.branch_for(issue)
                    .and_then(|branch| self.live.pr_statuses.get(branch))
            })
    }

    /// Comments waiting on the owner: unresolved review threads on the issue's
    /// open PRs, plus unposted tuicr drafts for its worktree or those PRs.
    /// Done cards never count.
    pub fn unresolved_comments(&self, issue: &Issue) -> u32 {
        self.comment_count(issue, |pr| pr.unresolved_threads)
    }

    /// Like `unresolved_comments`, but leaves out threads where you spoke
    /// last (`PrStatus::threads_awaiting_you`).
    pub fn comments_awaiting_you(&self, issue: &Issue) -> u32 {
        self.comment_count(issue, PrStatus::threads_awaiting_you)
    }

    fn comment_count(&self, issue: &Issue, threads: impl Fn(&PrStatus) -> u32) -> u32 {
        if issue.column == Column::Done {
            return 0;
        }
        let drafts = &self.live.tuicr_drafts;
        let mut total = self
            .resolved_worktree(issue)
            .and_then(|wt| drafts.by_worktree.get(&self.id.join(wt)))
            .copied()
            .unwrap_or(0);
        // Cached stack members, so a failed or loading stack refresh keeps the count.
        let mut numbers = self.issue_pr_numbers(issue);
        if numbers.is_empty() {
            numbers.extend(self.pr_for(issue).map(|pr| pr.number));
        }
        let open_prs = numbers
            .into_iter()
            .filter_map(|number| self.pr_by_number(number))
            .filter(|pr| pr.state == PrState::Open);
        for pr in open_prs {
            total += threads(pr) + drafts.by_pr_url.get(&pr.url).copied().unwrap_or(0);
        }
        total
    }

    pub fn stack_for_pr(&self, number: u32) -> Option<&GithubStack> {
        self.live
            .github_stacks
            .iter()
            .find(|stack| stack.pull_requests.iter().any(|pr| pr.number == number))
    }

    pub fn reconcile_stack_imports(
        &mut self,
        refreshed: &HashSet<u32>,
        protected: &HashSet<String>,
    ) -> usize {
        if refreshed.is_empty() {
            return 0;
        }
        let members: HashSet<u32> = self
            .issues
            .iter()
            .filter_map(|issue| issue.github_stack)
            .filter(|number| {
                refreshed.contains(number) && !self.live.stack_errors.contains_key(number)
            })
            .filter_map(|number| {
                self.live
                    .github_stacks
                    .iter()
                    .find(|stack| stack.number == number)
            })
            .flat_map(|stack| stack.pull_requests.iter().map(|pr| pr.number))
            .collect();
        if members.is_empty() {
            return 0;
        }
        let referenced: HashSet<_> = self
            .issues
            .iter()
            .flat_map(|issue| &issue.linked_issues)
            .map(|id| id.to_lowercase())
            .collect();
        let removable: HashSet<_> = self
            .issues
            .iter()
            .filter(|issue| {
                let session = issue.session_name(&self.config.project_name);
                issue.is_untouched_pr_import()
                    && issue
                        .github_pr_links
                        .iter()
                        .any(|link| members.contains(&link.number))
                    && !protected.contains(&issue.id)
                    && !referenced.contains(&issue.id.to_lowercase())
                    && !self.marked_issues.contains(&issue.id.to_lowercase())
                    && !self.live.active_sessions.contains(&session)
                    && !self.live.agent_statuses.contains_key(&session)
                    && self.detect_worktree(issue).is_none()
            })
            .map(|issue| issue.id.clone())
            .collect();
        if !removable.is_empty() {
            self.issues.retain(|issue| !removable.contains(&issue.id));
            self.clear_stale_link_filter();
            self.clamp_all_rows();
        }
        removable.len()
    }

    /// The known title of every PR a card was imported from. Taken before a
    /// PR poll is applied, it tells `refresh_imported_pr_titles` which PRs
    /// the poll renamed.
    pub fn imported_pr_titles(&self) -> HashMap<u32, String> {
        self.issues
            .iter()
            .filter_map(|issue| {
                let pr = self.pr_by_number(issue.imported_pr_number()?)?;
                Some((pr.number, pr.title.clone()))
            })
            .collect()
    }

    /// Retitles the cards imported from a PR whose title changed on GitHub
    /// (the rule is `Issue::follow_imported_pr_title`). `previous` is
    /// `imported_pr_titles` from before the poll. A `protected` card is
    /// open in the edit dialog, whose save would put the old title back.
    /// Marks the board dirty and returns true when a title changed.
    pub fn refresh_imported_pr_titles(
        &mut self,
        previous: &HashMap<u32, String>,
        protected: &HashSet<String>,
    ) -> bool {
        let fresh_titles: Vec<(usize, u32, String)> = self
            .issues
            .iter()
            .enumerate()
            .filter(|(_, issue)| !protected.contains(&issue.id))
            .filter_map(|(index, issue)| {
                let pr = self.pr_by_number(issue.imported_pr_number()?)?;
                (pr.title != issue.title).then(|| (index, pr.number, pr.title.clone()))
            })
            .collect();
        let mut changed = false;
        for (index, number, title) in fresh_titles {
            let before = previous.get(&number).map(String::as_str);
            changed |= self.issues[index].follow_imported_pr_title(before, &title);
        }
        if changed {
            self.mark_dirty();
        }
        changed
    }

    /// The Linear title a card follows: the name of the project it was
    /// imported from, else the title of the ticket it was imported from.
    fn imported_linear_title<'a>(
        issue: &Issue,
        tickets: &'a [LinearIssue],
        projects: &'a [LinearProject],
    ) -> Option<&'a str> {
        let imported_project = issue.linear_projects.iter().find(|link| link.imported);
        if let Some(link) = imported_project {
            let project = projects.iter().find(|project| project.id == link.id)?;
            return Some(&project.name);
        }
        let link = issue.linear_links.iter().find(|link| link.imported)?;
        let ticket = tickets.iter().find(|ticket| ticket.id == link.id)?;
        Some(&ticket.title)
    }

    /// Stores a successful Linear poll and retitles the cards imported from
    /// a ticket or project it found renamed (the rule is
    /// `Issue::follow_imported_linear_title`). A `protected` card is open in
    /// the edit dialog, whose save would put the old title back. Marks the
    /// board dirty and returns true when a card changed.
    pub fn apply_linear_poll(
        &mut self,
        result: &LinearPollResult,
        protected: &HashSet<String>,
    ) -> bool {
        let live = &self.live;
        let mut changed = false;
        for issue in &mut self.issues {
            if protected.contains(&issue.id) {
                continue;
            }
            let Some(current) =
                Self::imported_linear_title(issue, &result.issues, &result.projects)
            else {
                continue;
            };
            let previous =
                Self::imported_linear_title(issue, &live.linear_issues, &live.linear_projects);
            changed |= issue.follow_imported_linear_title(previous, current);
        }
        self.live.linear_issues = result.issues.clone();
        self.live.linear_projects = result.projects.clone();
        if changed {
            self.mark_dirty();
        }
        changed
    }

    pub fn sync_prs_as_issues(&mut self) -> (bool, Option<String>) {
        if !self.live.pr_poll_done {
            return (false, None);
        }

        let live_authored_numbers: HashSet<u32> =
            self.live.user_prs.iter().map(|pr| pr.number).collect();
        let live_review_numbers = self.pending_review_numbers();

        // Remove authored pr_imported issues whose PR is no longer in the live set
        // (closed, merged, or from a stale/wrong repo identity).
        // Review-requested issues are NOT removed, they get moved to Done instead.
        // So are authored ones whose session is still running: dropping the card
        // would leave the tmux window and agent orphaned with nothing on the board.
        let authored_prs_ready = self.live.authored_prs_ready != Some(false);
        let is_gone_authored_import = |issue: &Issue| {
            authored_prs_ready
                && issue.github_stack.is_none()
                && issue.is_any_pr_imported()
                && issue.primary_pr_import_source() != Some(PrImportSource::ReviewRequested)
                && !issue
                    .github_pr_links
                    .iter()
                    .any(|l| live_authored_numbers.contains(&l.number))
        };
        let project_name = &self.config.project_name;
        let active_sessions = &self.live.active_sessions;
        let has_live_session =
            |issue: &Issue| active_sessions.contains(&issue.session_name(project_name));

        let mut parked = 0usize;
        let parked_at = unix_now();
        for issue in &mut self.issues {
            if is_gone_authored_import(issue)
                && has_live_session(issue)
                && !issue.parked_after_pr_close
            {
                issue.move_to_column(Column::Done, parked_at);
                issue.parked_after_pr_close = true;
                parked += 1;
            }
        }

        let before = self.issues.len();
        self.issues
            .retain(|issue| !is_gone_authored_import(issue) || has_live_session(issue));
        let removed = before - self.issues.len();

        // A ReviewRequested tag is a one-time snapshot taken at import, and
        // saved state can hold one on a card for your own PR. Left alone it
        // sorts behind your real work forever, so retag it whenever the PR's
        // known author is you.
        let mut retagged = 0usize;
        if let Some(me) = self.live.github_user.clone() {
            let authors_by_number: HashMap<u32, &str> = self
                .live
                .pr_statuses_by_number
                .iter()
                .map(|(n, pr)| (*n, pr.author.as_str()))
                .collect();
            for issue in &mut self.issues {
                if issue.primary_pr_import_source() != Some(PrImportSource::ReviewRequested) {
                    continue;
                }
                for link in &mut issue.github_pr_links {
                    if authors_by_number.get(&link.number) == Some(&me.as_str()) {
                        link.import_source = Some(PrImportSource::Authored);
                    }
                }
                if issue.primary_pr_import_source() == Some(PrImportSource::Authored) {
                    retagged += 1;
                }
            }
        }

        // Move review-requested issues to Done when no longer pending
        let now = unix_now();
        let mut completed = 0usize;
        for issue in &mut self.issues {
            if self.live.review_prs_ready == Some(false) {
                continue;
            }
            if issue.github_stack.is_some() || !issue.is_any_pr_imported() {
                continue;
            }
            if issue.primary_pr_import_source() != Some(PrImportSource::ReviewRequested) {
                continue;
            }
            if issue.column == Column::Done {
                continue;
            }
            let has_live_review = issue
                .github_pr_links
                .iter()
                .any(|l| live_review_numbers.contains(&l.number));
            if !has_live_review {
                issue.column = Column::Done;
                issue.done_at = Some(now);
                completed += 1;
            }
        }

        // Build sets of already-claimed PRs for dedup
        let claimed_branches: HashSet<String> = self
            .issues
            .iter()
            .filter_map(|issue| self.branch_for(issue).map(|b| b.to_string()))
            .collect();

        let claimed_pr_numbers: HashSet<u32> = self
            .issues
            .iter()
            .flat_map(|issue| self.issue_pr_numbers(issue))
            .collect();

        let issue_ids: Vec<String> = self.issues.iter().map(|i| i.id.to_lowercase()).collect();

        let mut new_issues: Vec<Issue> = Vec::new();

        // Helper: check if a PR should be imported
        let should_import = |pr: &PrStatus,
                             claimed_branches: &HashSet<String>,
                             claimed_pr_numbers: &HashSet<u32>,
                             new_pr_numbers: &HashSet<u32>,
                             issue_ids: &[String]|
         -> bool {
            if pr.state != PrState::Open || pr.is_draft {
                return false;
            }
            // Fork branches live in another repo's namespace, so skip the
            // branch checks and dedup fork PRs by number only.
            if !pr.is_cross_repository {
                let branch = &pr.head_branch;
                if branch == "main" || branch == "master" {
                    return false;
                }
                if claimed_branches.contains(branch) {
                    return false;
                }
                let branch_lower = branch.to_lowercase();
                let has_prefix_match = issue_ids.iter().any(|id| {
                    branch_lower.starts_with(&format!("{}/", id))
                        || branch_lower.starts_with(&format!("{}-", id))
                });
                if has_prefix_match {
                    return false;
                }
            }
            !(claimed_pr_numbers.contains(&pr.number) || new_pr_numbers.contains(&pr.number))
        };

        let mut new_pr_numbers: HashSet<u32> = HashSet::new();

        // Import authored PRs
        let authored_prs: &[PrStatus] = if self.config.auto_import_authored_prs
            && self.live.authored_prs_ready != Some(false)
        {
            &self.live.user_prs
        } else {
            &[]
        };
        for pr in authored_prs {
            if !should_import(
                pr,
                &claimed_branches,
                &claimed_pr_numbers,
                &new_pr_numbers,
                &issue_ids,
            ) {
                continue;
            }
            new_pr_numbers.insert(pr.number);
            let id = self.next_issue_id_after(new_issues.len() as u32);
            new_issues.push(self.imported_pr_issue(id, pr, PrImportSource::Authored));
        }

        // Import review-requested PRs
        let review_prs: &[PrStatus] =
            if self.config.auto_import_reviews && self.live.review_prs_ready != Some(false) {
                &self.live.review_requested_prs
            } else {
                &[]
            };
        for pr in review_prs {
            if self
                .live
                .review_stacks
                .as_ref()
                .is_some_and(|map| !matches!(map.get(&pr.number), Some(None)))
                && !self.live.review_stack_fallback.contains(&pr.number)
            {
                continue;
            }
            if self
                .live
                .github_user
                .as_deref()
                .is_some_and(|user| pr.author.eq_ignore_ascii_case(user))
            {
                continue;
            }
            if !should_import(
                pr,
                &claimed_branches,
                &claimed_pr_numbers,
                &new_pr_numbers,
                &issue_ids,
            ) {
                continue;
            }
            new_pr_numbers.insert(pr.number);
            let id = self.next_issue_id_after(new_issues.len() as u32);
            new_issues.push(self.imported_pr_issue(id, pr, PrImportSource::ReviewRequested));
        }

        let added = new_issues.len();
        self.issues.append(&mut new_issues);

        if added == 0 && removed == 0 && parked == 0 && completed == 0 && retagged == 0 {
            return (false, None);
        }

        let mut parts: Vec<String> = Vec::new();
        if added > 0 {
            parts.push(format!("Imported {}", count_of(added, "PR")));
        }
        if removed > 0 {
            parts.push(format!("Removed {}", count_of(removed, "stale PR")));
        }
        if parked > 0 {
            parts.push(format!(
                "Moved {} to Done, session still running",
                count_of(parked, "closed PR")
            ));
        }
        if completed > 0 {
            parts.push(format!("Completed {}", count_of(completed, "review")));
        }
        if parts.is_empty() {
            return (true, None);
        }
        (true, Some(parts.join(", ")))
    }

    /// Issue skeleton for a PR auto-imported into Code Review. Review-requested
    /// PRs get a review prompt; authored PRs get none.
    fn imported_pr_issue(&self, id: String, pr: &PrStatus, source: PrImportSource) -> Issue {
        let prompt = match source {
            PrImportSource::Authored => None,
            PrImportSource::ReviewRequested => {
                let body = self
                    .config
                    .review_prompt
                    .as_deref()
                    .unwrap_or(DEFAULT_REVIEW_PROMPT);
                Some(format!(
                    "Review this PR: #{} ({}). {}",
                    pr.number, pr.url, body
                ))
            }
        };
        let base = self.new_issue(id, pr.title.clone(), Column::CodeReview);
        Issue {
            pr_import_baseline: Some(PrImportBaseline {
                title: pr.title.clone(),
                prompt: prompt.clone(),
                agent_kind: base.agent_kind,
                agent_mode: base.agent_mode,
                number: pr.number,
                source,
            }),
            prompt,
            github_pr_links: vec![LinkedGithubPr {
                number: pr.number,
                imported: true,
                import_source: Some(source),
            }],
            ..base
        }
    }

    /// Poll class per issue-backed worktree, driving the git worker's adaptive
    /// cadence: In-Progress worktrees are `Hot` (refreshed every cycle), Done
    /// worktrees are `Skip` (status frozen), everything else is `Cold`. The
    /// worker treats any worktree not in this map (e.g. an independent clone in
    /// the container) as `Cold`.
    pub fn worktree_poll_classes(&self) -> HashMap<String, PollClass> {
        let mut classes: HashMap<String, PollClass> = HashMap::new();
        for issue in &self.issues {
            let Some(worktree) = &issue.worktree else {
                continue;
            };
            let class = match issue.column {
                Column::InProgress => PollClass::Hot,
                Column::Done => PollClass::Skip,
                _ => PollClass::Cold,
            };
            // A worktree shared by multiple issues takes the highest-priority
            // class (Hot > Cold > Skip) so an in-progress issue is never
            // starved by a Done sibling.
            let current = classes.entry(worktree.clone()).or_insert(class);
            *current = (*current).max(class);
        }
        classes
    }

    pub fn freeze_worktree_status(&mut self, worktree: &str) {
        if let Some(status) = self.live.worktree_statuses.get(worktree).copied() {
            self.live
                .frozen_worktree_statuses
                .insert(worktree.to_string(), status);
        }
        if let Some(branch) = self.live.worktree_branches.get(worktree).cloned() {
            self.live
                .frozen_worktree_branches
                .insert(worktree.to_string(), branch);
        }
    }

    pub fn unfreeze_worktree_status(&mut self, worktree: &str) {
        self.live.frozen_worktree_statuses.remove(worktree);
        self.live.frozen_worktree_branches.remove(worktree);
    }

    /// Record a finished prune: the removed worktrees leave their issues
    /// and the git poll cache.
    pub fn apply_prune_outcome(&mut self, outcome: &crate::prune::PruneOutcome, now: u64) {
        crate::prune::apply_outcome_to_issues(&mut self.issues, outcome, now);
        for worktree in outcome.removed_worktrees() {
            self.forget_worktree(worktree);
        }
        self.last_prune_at = Some(now);
        self.mark_dirty();
    }

    /// Drop a removed worktree from the git poll cache. Until the next poll
    /// the cache still lists it, and `auto_assign_worktrees` would hand it
    /// straight back to its issue.
    pub fn forget_worktree(&mut self, worktree: &str) {
        self.live.worktree_statuses.remove(worktree);
        self.live.worktree_branches.remove(worktree);
        self.unfreeze_worktree_status(worktree);
    }

    pub fn issues_needing_session_cleanup(&self, now: u64) -> Vec<usize> {
        self.issues
            .iter()
            .enumerate()
            .filter(|(_, issue)| {
                if issue.column != Column::Done || issue.parked_after_pr_close {
                    return false;
                }
                let Some(done_at) = issue.done_at else {
                    return false;
                };
                if now.saturating_sub(done_at) < self.config.done_session_ttl {
                    return false;
                }
                let session_name = issue.session_name(&self.config.project_name);
                if !self.is_session_alive(&session_name) {
                    return false;
                }
                // Stop re-qualifying a session that already exhausted its kill
                // attempts, otherwise the poller would keep it in the list every
                // ~2s forever.
                self.live
                    .cleanup_attempts
                    .get(&session_name)
                    .copied()
                    .unwrap_or(0)
                    < MAX_CLEANUP_ATTEMPTS
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    /// Drive one tick of Done-TTL session cleanup for this project. Increments
    /// the per-session attempt counter, optimistically drops the session from
    /// `active_sessions` (the poller re-adds it if the kill fails), and returns
    /// the work the caller must perform: sessions to kill in background threads,
    /// issue ids whose in-flight launch should be invalidated, and a message per
    /// session that hit the attempt cap.
    ///
    /// Shared by the focused project and every swimlane so all worker-owning
    /// projects get TTL cleanup, not just the focused one.
    pub fn drive_session_cleanup(&mut self, now: u64) -> SessionCleanupPlan {
        let mut plan = SessionCleanupPlan::default();

        for idx in self.issues_needing_session_cleanup(now) {
            let session_name = self.issues[idx].session_name(&self.config.project_name);
            let attempts = self
                .live
                .cleanup_attempts
                .entry(session_name.clone())
                .or_insert(0);
            *attempts += 1;
            let attempt_count = *attempts;

            plan.needs_redraw = true;
            plan.invalidate_issue_ids.push(self.issues[idx].id.clone());

            // Optimistically remove so we don't re-spawn a kill thread on every
            // 50ms tick while waiting for the ~2s poll. The counter (reset only
            // by `apply_session_poll`) is what bounds retries: if the kill fails
            // the poll re-adds the session and it re-qualifies, up to the cap.
            self.live.active_sessions.remove(&session_name);

            if attempt_count >= MAX_CLEANUP_ATTEMPTS {
                plan.give_up_messages.push(format!(
                    "Failed to kill session '{session_name}' after {MAX_CLEANUP_ATTEMPTS} attempts; giving up"
                ));
            }
            plan.kill_sessions.push(session_name);
        }

        plan
    }

    /// Apply a fresh tmux poll to `active_sessions` and drop the cleanup-attempt
    /// counter for any session the poll confirms is gone. The poll is the only
    /// authoritative signal that a session genuinely died: cleanup optimistically
    /// removes a session from `active_sessions` between polls, so resetting the
    /// counter off that local state would clear it every tick and defeat the cap.
    /// Returns whether `active_sessions` changed.
    pub fn apply_session_poll(&mut self, sessions: &HashSet<String>) -> bool {
        self.live
            .cleanup_attempts
            .retain(|name, _| sessions.contains(name));
        if self.live.active_sessions == *sessions {
            return false;
        }
        self.live.active_sessions = sessions.clone();
        true
    }

    /// Takes in what a session poll says about the agents: when each session
    /// was created, which agents have exited and when the poll ran. Returns
    /// whether any card's agent status changed with it.
    pub fn apply_session_facts(&mut self, poll: &crate::external::mux::SessionPoll) -> bool {
        let statuses = |project: &Project| -> Vec<AgentStatus> {
            project
                .issues
                .iter()
                .map(|issue| project.resolved_agent_status(issue))
                .collect()
        };
        let before = statuses(self);
        if self.live.session_created != poll.created {
            self.live.session_created.clone_from(&poll.created);
        }
        if self.live.exited_sessions != poll.exited {
            self.live.exited_sessions.clone_from(&poll.exited);
        }
        self.live.polled_at = poll.at;
        before != statuses(self)
    }

    /// Takes in when each session was last looked at. A time only moves
    /// forward, so a reply read while attached stays read after you leave.
    /// Returns whether a reply went from unread to read.
    pub fn apply_sessions_seen(&mut self, seen: &HashMap<String, u64>) -> bool {
        let live = &mut self.live;
        live.session_seen.retain(|name, _| seen.contains_key(name));
        let mut read_a_reply = false;
        for (name, &at) in seen {
            let known = live.session_seen.get(name).copied();
            if known.is_some_and(|known| known >= at) {
                continue;
            }
            let replied = live
                .agent_statuses
                .get(name)
                .and_then(|info| info.replied_at)
                .map(|ms| ms / 1000);
            read_a_reply |= replied
                .is_some_and(|replied| known.is_none_or(|known| replied > known) && replied <= at);
            live.session_seen.insert(name.clone(), at);
        }
        read_a_reply
    }

    /// The reply an idle agent left since you last looked at its session,
    /// or `None` when there is none or you've seen it. Not a reason the card
    /// needs you: the agent is done, not blocked. Done cards never count.
    pub fn unread_reply(&self, issue: &Issue) -> Option<UnreadReply<'_>> {
        if issue.column == Column::Done || self.resolved_agent_status(issue) != AgentStatus::Idle {
            return None;
        }
        let session = issue.session_name(&self.config.project_name);
        let info = self.live.agent_statuses.get(&session)?;
        let replied = info.replied_at? / 1000;
        let seen = *self.live.session_seen.get(&session)?;
        if replied <= seen {
            return None;
        }
        Some(UnreadReply {
            // Unknown until the first session poll gives a clock.
            age_secs: self.live.polled_at.checked_sub(replied),
            // Older hooks stored the first line of any reply.
            question: info.reply.as_deref().filter(|text| text.ends_with('?')),
        })
    }

    pub fn unread_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|issue| self.unread_reply(issue).is_some())
            .count()
    }

    /// What a waiting agent asks: its question, or the tool call it wants
    /// approved.
    pub fn agent_prompt(&self, issue: &Issue) -> Option<&str> {
        let waiting = matches!(
            self.resolved_agent_status(issue),
            AgentStatus::WaitingInput
                | AgentStatus::WaitingPermission
                | AgentStatus::WaitingApproval
        );
        if !waiting {
            return None;
        }
        let session = issue.session_name(&self.config.project_name);
        self.live.agent_statuses.get(&session)?.prompt.as_deref()
    }

    pub fn can_browse_github(&self) -> bool {
        self.github_available || self.has_github_prs()
    }

    pub fn has_github_prs(&self) -> bool {
        self.live.has_github_prs() || self.issues.iter().any(Issue::has_pr)
    }

    pub fn filtered_linear_issues<'a>(
        &'a self,
        picker: &LinearPickerState,
    ) -> Vec<&'a LinearIssue> {
        let query = picker.search.to_lowercase();
        self.live
            .linear_issues
            .iter()
            .filter(|i| {
                query.is_empty()
                    || i.title.to_lowercase().contains(&query)
                    || i.identifier.to_lowercase().contains(&query)
                    || i.team_key.to_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn filtered_linear_projects<'a>(
        &'a self,
        picker: &LinearPickerState,
    ) -> Vec<&'a LinearProject> {
        let query = picker.search.to_lowercase();
        self.live
            .linear_projects
            .iter()
            .filter(|p| query.is_empty() || p.name.to_lowercase().contains(&query))
            .collect()
    }

    pub fn filtered_github_prs<'a>(
        &'a self,
        picker: &LinearPickerState,
    ) -> Vec<GithubPickerEntry<'a>> {
        let query = picker.search.to_lowercase();
        let mut numbers = self.linked_pr_numbers();
        numbers.extend(self.live.pr_statuses_by_number.keys().copied());
        numbers.extend(
            self.live
                .pr_statuses
                .values()
                .chain(self.live.user_prs.iter())
                .chain(self.live.review_requested_prs.iter())
                .map(|pr| pr.number),
        );
        numbers.sort_unstable();
        numbers.dedup();
        // Newest first.
        numbers
            .into_iter()
            .rev()
            .map(|number| GithubPickerEntry {
                number,
                status: self.pr_by_number(number),
            })
            .filter(|entry| {
                query.is_empty()
                    || entry.number.to_string().contains(&query)
                    || entry.status.is_some_and(|pr| {
                        pr.title.to_lowercase().contains(&query)
                            || pr.author.to_lowercase().contains(&query)
                            || pr.head_branch.to_lowercase().contains(&query)
                    })
            })
            .collect()
    }

    pub fn next_issue_id(&self) -> String {
        self.next_issue_id_after(0)
    }

    fn next_issue_id_after(&self, offset: u32) -> String {
        crate::ops::next_issue_id_after(
            &self.issues,
            &self.deleted_issues,
            &self.config.project_name,
            offset,
        )
    }

    /// Apply a background refresh without moving the cursor off its card.
    /// With the needs-you filter on, cards drop in and out on every poll, so
    /// the selected card is found again by id; the filter turns itself off
    /// once nothing needs you, rather than leave an empty board.
    pub fn keep_selection<T>(&mut self, refresh: impl FnOnce(&mut Self) -> T) -> T {
        self.keep_selected_issue(|project| {
            let result = refresh(project);
            if project.filter.needs_you && project.attention_count() == 0 {
                project.filter.needs_you = false;
            }
            result
        })
    }

    /// Run `change` (e.g. a filter toggle) and put the cursor back on the card
    /// it was on, if that card is still visible in the selected column.
    fn keep_selected_issue<T>(&mut self, change: impl FnOnce(&mut Self) -> T) -> T {
        let selected = self.selected_issue().map(|issue| issue.id.clone());
        let result = change(self);
        self.select_in_column(selected.as_deref());
        result
    }

    /// Put the cursor on the card with `id` if the selected column shows it.
    fn select_in_column(&mut self, id: Option<&str>) {
        let row = self
            .issues_in_column(self.cursor.column)
            .iter()
            .position(|(_, issue)| Some(issue.id.as_str()) == id);
        if let Some(row) = row {
            *self.cursor.row_mut() = row;
        }
        self.clamp_all_rows();
    }

    fn leave_collapsed_done(&mut self) {
        if self.filter.done_collapsed() && self.cursor.column == Column::Done {
            self.cursor.column = Column::CodeReview;
        }
    }

    pub fn clamp_all_rows(&mut self) {
        for column in Column::ALL {
            self.clamp_row_in(column);
        }
    }

    fn clamp_row(&mut self) {
        self.clamp_row_in(self.cursor.column);
    }

    fn clamp_row_in(&mut self, column: Column) {
        let count = self.column_count(column);
        let row = &mut self.cursor.rows[column.index()];
        *row = (*row).min(count.saturating_sub(1));
    }

    fn focus_first_match(&mut self) {
        for column in Column::ALL {
            if self.column_count(column) > 0 {
                self.cursor.place(column, 0);
                return;
            }
        }
    }
}

/// Finds a worktree directory by dash-bounded substring match of the issue ID.
/// Shortest match wins (e.g. `bork-1` preferred over `bork-1-extended`).
fn match_worktree<'a>(
    issue_id: &str,
    dir_names: impl Iterator<Item = &'a String>,
) -> Option<&'a str> {
    let issue_id_lower = issue_id.to_lowercase();
    let mut best: Option<&str> = None;
    for dir_name in dir_names {
        let dir_lower = dir_name.to_lowercase();
        let Some(pos) = dir_lower.find(&issue_id_lower) else {
            continue;
        };
        let before_ok = pos == 0 || dir_lower.as_bytes()[pos - 1] == b'-';
        let end = pos + issue_id_lower.len();
        let after_ok = end == dir_lower.len() || dir_lower.as_bytes()[end] == b'-';
        if before_ok && after_ok && best.is_none_or(|b| dir_name.len() < b.len()) {
            best = Some(dir_name.as_str());
        }
    }
    best
}

/// The project list. Whether it is open is part of `App::overlay`
/// (`App::sidebar_open`).
pub struct SidebarState {
    pub selected: usize,
    pub swimlanes: Vec<ProjectId>,
}

/// Rename in progress. Holds the project id so a reload that shifts the
/// list can't move the rename onto another row.
#[derive(Debug)]
pub struct ProjectRename {
    pub project_id: ProjectId,
    pub buffer: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardSize {
    Full,
    Medium,
}

#[derive(Debug, Clone)]
pub struct ActionContext {
    pub project_id: ProjectId,
}

#[derive(Debug)]
pub struct StackDetailsState {
    pub project_id: ProjectId,
    pub issue_id: String,
    pub selected: usize,
}

#[derive(Clone, Copy)]
pub struct GithubPickerEntry<'a> {
    pub number: u32,
    pub status: Option<&'a PrStatus>,
}

impl GithubPickerEntry<'_> {
    pub fn title(&self) -> &str {
        self.status
            .map(|pr| pr.title.as_str())
            .unwrap_or("Status unavailable")
    }
}

#[derive(Debug)]
pub struct LinearPickerState {
    pub search: String,
    pub selected: usize,
    pub purpose: PickerPurpose,
}

impl LinearPickerState {
    pub fn is_attach(&self) -> bool {
        matches!(self.purpose, PickerPurpose::Attach(_))
    }
}

#[derive(Debug)]
pub struct LinkPickerState {
    /// The issue being linked from. Candidates are other issues in the same
    /// project; Enter toggles a link with the highlighted candidate.
    pub anchor_id: String,
    pub search: String,
    pub selected: usize,
}

#[derive(Debug, Clone)]
pub struct PruneDialogState {
    pub project_id: ProjectId,
    pub candidates: Vec<PruneCandidate>,
    pub selected: usize,
    pub error: Option<String>,
    pub loading: bool,
}

impl PruneDialogState {
    pub fn new(project_id: ProjectId, candidates: Vec<PruneCandidate>) -> Self {
        Self {
            project_id,
            candidates,
            selected: 0,
            error: None,
            loading: false,
        }
    }

    pub fn unknown_status_names(&self) -> Vec<String> {
        self.candidates
            .iter()
            .filter(|c| c.status.is_none())
            .map(|c| c.worktree.clone())
            .collect()
    }

    pub fn apply_statuses(&mut self, mut statuses: HashMap<String, WorktreeStatus>) {
        self.loading = false;
        for candidate in &mut self.candidates {
            if candidate.status.is_some() {
                continue;
            }
            let Some(status) = statuses.remove(&candidate.worktree) else {
                continue;
            };
            candidate.status = Some(status);
            if !candidate.touched {
                candidate.action = candidate.default_action();
            }
        }
    }

    pub fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
        }
    }

    pub fn move_down(&mut self) {
        if self.selected + 1 < self.candidates.len() {
            self.selected += 1;
        }
    }

    pub fn toggle_current(&mut self) {
        let Some(candidate) = self.candidates.get_mut(self.selected) else {
            return;
        };
        candidate.action = match candidate.action {
            PruneAction::Keep => PruneAction::Remove,
            PruneAction::Remove => PruneAction::Keep,
        };
        candidate.touched = true;
        self.error = None;
    }

    pub fn select_all_remove(&mut self) {
        self.set_all(PruneAction::Remove);
    }

    pub fn select_all_keep(&mut self) {
        self.set_all(PruneAction::Keep);
    }

    fn set_all(&mut self, action: PruneAction) {
        for candidate in &mut self.candidates {
            candidate.action = action;
            candidate.touched = true;
        }
        self.error = None;
    }

    pub fn remove_count(&self) -> usize {
        self.candidates
            .iter()
            .filter(|c| c.action == PruneAction::Remove)
            .count()
    }

    pub fn dirty_remove_count(&self) -> usize {
        self.candidates
            .iter()
            .filter(|c| c.action == PruneAction::Remove && c.is_dirty())
            .count()
    }
}

#[derive(Debug, Clone)]
pub enum ConfirmAction {
    /// Each action holds every issue it applies to: the one under the cursor,
    /// or all marked issues.
    KillSession {
        issue_ids: Vec<String>,
        project_id: ProjectId,
    },
    DeleteIssue {
        /// Stored by ID, not index: background workers can reorder/remove
        /// issues while the confirm prompt is open.
        issue_ids: Vec<String>,
        project_id: ProjectId,
    },
    /// Kill the session, run teardown, remove the worktree, then move the
    /// issue to Done. Stored by ID for the same reason as `DeleteIssue`.
    ArchiveIssue {
        issue_ids: Vec<String>,
        project_id: ProjectId,
        attempt: ArchiveAttempt,
    },
    /// Remove worktrees a prune kept because their issue plan couldn't be
    /// saved, losing the plans.
    ForcePrune {
        project_id: ProjectId,
        targets: Vec<crate::prune::PruneTarget>,
    },
    /// Unregister the project. Its files stay on disk.
    RemoveProject { project_id: ProjectId },
    /// Close the bork window. bork keeps running in its tmux session.
    CloseWindow,
    /// Quit bork. Agent sessions keep running in tmux.
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveAttempt {
    /// Stops short when the worktree can't be removed without losing
    /// something.
    First,
    /// Retry of an attempt that stopped short: go past what stopped it and
    /// discard uncommitted changes. The teardown is skipped, since it
    /// already ran, except for the issues in `teardown_due`, whose first
    /// attempt stopped before it (an unsaved plan).
    Forced { teardown_due: Vec<String> },
}

impl ConfirmAction {
    /// Whether Enter answers yes. A delete needs an explicit `y`, so a stray
    /// Enter (right after `d`, next to `D` for Move to Done) can't confirm it.
    pub fn enter_confirms(&self) -> bool {
        !matches!(self, ConfirmAction::DeleteIssue { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSource {
    Linear,
    LinearProject,
    GitHub,
}

impl ImportSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Linear => "Linear",
            Self::LinearProject => "Projects",
            Self::GitHub => "GitHub",
        }
    }
}

pub use crate::dialog_state::{DialogField, DialogState};
mod board_filter;
pub use board_filter::BoardFilter;

mod overlay;
pub use overlay::{Overlay, PickerPurpose};

/// 3-way merge of the deleted list, keyed by id and delete time. An entry
/// either side added since base is kept; one either side removed since base
/// (restored or purged) stays removed. An entry on both sides only changes
/// when a restore hands it a link, so the file's version wins when memory's
/// is untouched, and links from both are kept when both changed.
fn merge_deleted_issues(
    memory: &[DeletedIssue],
    base: &[DeletedIssue],
    file: &[DeletedIssue],
) -> Vec<DeletedIssue> {
    let key = |entry: &DeletedIssue| (entry.issue.id.to_lowercase(), entry.deleted_at);
    let base_by_key: HashMap<_, &DeletedIssue> = base.iter().map(|e| (key(e), e)).collect();
    let file_by_key: HashMap<_, &DeletedIssue> = file.iter().map(|e| (key(e), e)).collect();
    let memory_keys: HashSet<_> = memory.iter().map(key).collect();

    let mut merged = Vec::new();
    for entry in memory {
        let entry_key = key(entry);
        let base_entry = base_by_key.get(&entry_key).copied();
        let Some(file_entry) = file_by_key.get(&entry_key).copied() else {
            // Missing from the file: removed there if base had it, else new here.
            if base_entry.is_none() {
                merged.push(entry.clone());
            }
            continue;
        };
        if base_entry == Some(entry) {
            merged.push(file_entry.clone());
            continue;
        }
        let mut kept = entry.clone();
        for linked_id in &file_entry.issue.linked_issues {
            kept.issue.add_link(linked_id);
        }
        merged.push(kept);
    }
    merged.extend(
        file.iter()
            .filter(|entry| {
                let entry_key = key(entry);
                !memory_keys.contains(&entry_key) && !base_by_key.contains_key(&entry_key)
            })
            .cloned(),
    );
    merged.sort_by_key(|entry| entry.deleted_at);
    merged
}

/// 3-way field merge: for each field, if file diverged from base but memory didn't,
/// take the file value. If both diverged, memory wins.
fn merge_issue_fields(memory: &mut Issue, base: &Issue, file: &Issue) {
    // Compile-time coverage guard: destructuring forces a build error when
    // `Issue` grows a field, so nobody can add one that silently falls through
    // to memory-wins semantics. This binding does no work; it only names every
    // field so the compiler flags omissions. When adding a field, wire it into
    // a merge_field!() call below (or the sessions/kind logic) before renaming
    // its binding here.
    let Issue {
        // Merged per-field via merge_field!() below.
        id: _, // stable key, never merged
        title: _,
        kind: _,
        column: _,
        agent_kind: _,
        agent_mode: _,
        prompt: _,
        model: _,
        worktree: _,
        done_at: _,
        pruned_at: _,
        setup_ran: _,
        linear_links: _,
        linear_projects: _,
        github_pr_links: _,
        github_stack: _,
        pr_import_baseline: _,
        stack_review_import: _,
        linear_title: _,
        linked_issues: _,
        parked_after_pr_close: _,
        rolled_up: _,
        kind_brief_pending: _,
        // Merged entry-wise below.
        sessions: _,
        // Legacy fields are zeroed on both sides by migrate_legacy_fields at
        // load (types.rs), so they never diverge and need no merge.
        session_id: _,
        linear_id: _,
        linear_identifier: _,
        linear_url: _,
        linear_imported: _,
        pr_number: _,
        pr_imported: _,
        pr_import_source: _,
    } = memory;

    macro_rules! merge_field {
        ($field:ident) => {
            if memory.$field == base.$field && file.$field != base.$field {
                memory.$field = file.$field.clone();
            }
        };
    }
    merge_field!(title);
    merge_field!(kind);
    merge_field!(column);
    merge_field!(agent_kind);
    merge_field!(agent_mode);
    merge_field!(prompt);
    // A file-side model was picked for the file's agent; don't pair it with
    // an agent switch made in memory.
    if memory.agent_kind == base.agent_kind {
        merge_field!(model);
    }
    merge_field!(worktree);
    merge_field!(done_at);
    merge_field!(pruned_at);
    merge_field!(setup_ran);
    merge_field!(linear_links);
    merge_field!(linear_projects);
    merge_field!(github_pr_links);
    merge_field!(github_stack);
    merge_field!(pr_import_baseline);
    merge_field!(stack_review_import);
    merge_field!(linear_title);
    merge_field!(linked_issues);
    merge_field!(parked_after_pr_close);
    merge_field!(rolled_up);

    merge_field!(kind_brief_pending);

    // `sessions` merges entry-wise: per-agent entries are independent, so a
    // concurrent write to one agent's session (e.g. `bork issue start` from a
    // spawned agent) must not clobber another agent's entry held in memory.
    // A kind change keeps the sessions, so it needs no special case here.
    for agent in AgentKind::ALL {
        if memory.sessions.get(&agent) == base.sessions.get(&agent)
            && file.sessions.get(&agent) != base.sessions.get(&agent)
        {
            match file.sessions.get(&agent) {
                Some(sid) => memory.sessions.insert(agent, sid.clone()),
                None => memory.sessions.remove(&agent),
            };
        }
    }

    // Kind and projects merge separately, so a kind change on one side and a
    // project attach on the other could combine into projects on an issue
    // that can't carry them.
    if !memory.kind.links_linear_projects() {
        memory.linear_projects.clear();
    }
    // Same for a kind change on one side and a roll-up on the other.
    if memory.kind != IssueKind::Orchestrator {
        memory.rolled_up = false;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageKind {
    #[default]
    Info,
    Warning,
    Error,
}

/// Whether a board in memory is also in state.json.
enum SaveState {
    Saved,
    Dirty,
    /// The last save failed, so the changes are still only in memory.
    Failed {
        /// Shown in the status bar until a save works.
        warning: String,
        retry_at: Instant,
    },
}

/// The status bar message together with when it goes away, so a message
/// can't be shown without its timer or keep a stale one.
struct StatusMessage {
    text: String,
    kind: MessageKind,
    expires_at: Instant,
}

/// Optional tools that are installed and set up on this machine. The same
/// for every project. Each stays false until its startup check has come
/// back, and a tool that isn't there never flips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tools {
    pub linear: bool,
    pub tuicr: bool,
}

pub struct App {
    pub projects: Vec<Project>,
    pub focused_project: ProjectId,
    pub focused_swimlane: usize,
    pub sidebar: Option<SidebarState>,
    /// What is open over the board, and so where key presses go.
    overlay: Overlay,
    /// Archives that stopped short and wait to be offered as a force archive
    /// once the board is back in Normal mode.
    pub queued_force_archives: Vec<(ProjectId, String, ForceRequired)>,
    /// Worktrees a prune kept because their plan couldn't be saved, waiting
    /// to be offered for removal anyway, like `queued_force_archives`.
    pub queued_force_prunes: Vec<(ProjectId, Vec<crate::prune::PruneTarget>)>,
    pub should_quit: bool,
    pub close_window_requested: bool,
    /// Set with `show_message` and friends, read with `message()`.
    message: Option<StatusMessage>,
    /// The last undoable action, cleared once undone.
    pub undo: Option<UndoEntry>,
    pub busy_count: usize,
    /// When the spinner first became visible. Used to hold it on screen for
    /// at least `BUSY_MIN_VISIBLE` after `busy_count` drops back to zero so
    /// quick actions don't blink in and out.
    pub busy_visible_since: Option<Instant>,
    pub spinner_tick: usize,
    /// Change it through `begin_launch`, `invalidate_launch` and
    /// `finish_launch`.
    pub launches: HashMap<LaunchKey, Launch>,
    /// Issues whose session is being killed so a saved edit can switch
    /// agent or kind. They can't launch until the kill's result arrives, or
    /// the launch would reattach to the session that is going away.
    pub session_resets: HashSet<LaunchKey>,
    /// The import picker's tab. Kept while the picker is closed, so it
    /// reopens on the tab it was left on.
    pub picker_tab: ImportSource,
    pub update_available: bool,
    pub tools: Tools,
    /// Latest backup worker status; only warnings render.
    pub backup: crate::backup::schedule::BackupIndicator,
    /// A "back up now" is in flight (owns one `busy_count`).
    pub backup_manual_pending: bool,
    /// Skipped no-remote repos from the last successful report, so the
    /// warning about them shows once per change (and once per TUI session,
    /// since this starts empty).
    pub backup_local_only: Vec<std::path::PathBuf>,
    /// Last `backup.json` write failure logged, so an hourly repeat isn't.
    pub backup_status_warning: Option<String>,
    /// Header warning derived from `backup` and the clock; refreshed by
    /// `refresh_backup_warning` so rendering stays pure.
    pub backup_warning: Option<String>,
    /// How the board looks.
    pub theme: &'static dyn crate::ui::theme::Theme,
}

impl App {
    pub fn new(config: AppConfig, state: AppState) -> Self {
        let project = Project::new(config, state);
        let focused_id = project.id();
        App {
            projects: vec![project],
            focused_project: focused_id,
            focused_swimlane: 0,
            sidebar: None,
            overlay: Overlay::None,
            queued_force_archives: Vec::new(),
            queued_force_prunes: Vec::new(),
            should_quit: false,
            close_window_requested: false,
            message: None,
            undo: None,
            busy_count: 0,
            busy_visible_since: None,
            spinner_tick: 0,
            launches: HashMap::new(),
            session_resets: HashSet::new(),
            picker_tab: ImportSource::Linear,
            update_available: false,
            tools: Tools::default(),
            backup: Default::default(),
            backup_manual_pending: false,
            backup_warning: None,
            theme: &crate::ui::theme::Classic,
            backup_local_only: Vec::new(),
            backup_status_warning: None,
        }
    }

    pub fn add_background_project(&mut self, config: AppConfig, state: AppState) {
        let mut project = Project::new(config, state);
        // The search and the collapsed Done column apply to every board,
        // also one added later.
        project.filter.set_query(self.search_query());
        project.filter.collapse_done = self.projects.iter().any(|other| other.filter.collapse_done);
        self.projects.push(project);
    }

    pub fn enable_sidebar(&mut self) {
        if self.projects.len() > 1 {
            self.sidebar = Some(SidebarState {
                selected: 0,
                swimlanes: vec![self.focused_project.clone()],
            });
        }
    }

    pub fn known_project_roots(&self) -> HashSet<ProjectId> {
        self.projects.iter().map(|p| p.id()).collect()
    }

    /// `registry` should be read on the main thread: the reload thread's
    /// snapshot can predate a rename or move made while it ran.
    pub fn apply_reload_result(
        &mut self,
        result: crate::global_config::ReloadResult,
        registry: &[crate::global_config::ProjectEntry],
    ) {
        self.remove_projects(&result.removed_projects);
        for (config, state) in result.new_projects {
            self.add_background_project(config, state);
        }
        self.sync_with_registry(registry);
        if self.projects.len() > 1 && self.sidebar.is_none() {
            self.enable_sidebar();
        }
    }

    /// Applies registry labels and order. Projects missing from the registry
    /// lose their label and go last.
    pub fn sync_with_registry(&mut self, entries: &[crate::global_config::ProjectEntry]) {
        let paths: Vec<ProjectId> = entries
            .iter()
            .map(|entry| crate::global_config::normalize_path(&entry.path))
            .collect();
        let selected_id = self.sidebar_selected_id();

        let mut ranked: Vec<(usize, Project)> = std::mem::take(&mut self.projects)
            .into_iter()
            .map(|mut project| {
                let position = paths.iter().position(|path| *path == project.id);
                project.label = position.and_then(|i| entries[i].label.clone());
                (position.unwrap_or(usize::MAX), project)
            })
            .collect();
        ranked.sort_by_key(|(position, _)| *position);
        self.projects = ranked.into_iter().map(|(_, project)| project).collect();

        if let Some(id) = selected_id {
            self.select_sidebar_project(&id);
        }
    }

    pub fn project_display_name(&self, id: &ProjectId) -> String {
        self.find_project(id)
            .map(|p| p.display_name().to_string())
            .unwrap_or_default()
    }

    pub fn sidebar_selected_id(&self) -> Option<ProjectId> {
        let sidebar = self.sidebar.as_ref()?;
        self.projects.get(sidebar.selected).map(|p| p.id())
    }

    fn select_sidebar_project(&mut self, id: &ProjectId) {
        let index = self.project_index(id);
        if let (Some(sidebar), Some(index)) = (self.sidebar.as_mut(), index) {
            sidebar.selected = index;
        }
    }

    /// Swaps the selected sidebar project with its neighbour and returns the
    /// new order, or `None` at the edge of the list.
    pub fn move_sidebar_project(&mut self, up: bool) -> Option<Vec<ProjectId>> {
        let selected = self.sidebar.as_ref()?.selected;
        let target = if up {
            selected.checked_sub(1)?
        } else {
            selected + 1
        };
        if target >= self.projects.len() {
            return None;
        }
        self.projects.swap(selected, target);
        self.sidebar.as_mut()?.selected = target;
        Some(self.projects.iter().map(|p| p.id()).collect())
    }

    /// Drops projects that left the registry. The focused project is kept so
    /// the board always has something to show.
    pub(crate) fn remove_projects(&mut self, ids: &[ProjectId]) {
        let to_remove: HashSet<&ProjectId> = ids
            .iter()
            .filter(|id| **id != self.focused_project)
            .collect();
        // Selection and focused lane are indices, so remember what they point
        // at and re-find it after the lists shrink.
        let active_id = self.active_project_id();
        let old_selected = self.sidebar.as_ref().map_or(0, |sidebar| sidebar.selected);
        let selected_id = self.sidebar_selected_id();

        self.projects.retain(|p| !to_remove.contains(&p.id()));

        // A removed selection stays on the same row rather than jumping to the top.
        let selected = selected_id
            .and_then(|id| self.projects.iter().position(|p| p.id() == id))
            .unwrap_or_else(|| old_selected.min(self.projects.len().saturating_sub(1)));
        if let Some(ref mut sidebar) = self.sidebar {
            sidebar.swimlanes.retain(|id| !to_remove.contains(id));
            if sidebar.swimlanes.is_empty() {
                sidebar.swimlanes.push(self.focused_project.clone());
            }
            sidebar.selected = selected;
        }
        self.focused_swimlane = self
            .visible_swimlanes()
            .iter()
            .position(|id| *id == active_id)
            .unwrap_or(0);
    }

    pub fn find_project(&self, id: &ProjectId) -> Option<&Project> {
        self.projects.iter().find(|p| p.id() == *id)
    }

    pub fn find_project_mut(&mut self, id: &ProjectId) -> Option<&mut Project> {
        self.projects.iter_mut().find(|p| p.id() == *id)
    }

    pub(crate) fn project_index(&self, id: &ProjectId) -> Option<usize> {
        self.projects.iter().position(|p| p.id() == *id)
    }

    pub fn project(&self) -> &Project {
        self.find_project(&self.focused_project)
            .expect("focused project not found")
    }

    pub fn project_mut(&mut self) -> &mut Project {
        let id = self.focused_project.clone();
        self.find_project_mut(&id)
            .expect("focused project not found")
    }

    pub fn active_project_id(&self) -> ProjectId {
        let lanes = self.visible_swimlanes();
        let id = lanes
            .get(self.focused_swimlane)
            .cloned()
            .unwrap_or_else(|| self.focused_project.clone());
        debug_assert!(
            self.find_project(&id).is_some(),
            "active project {:?} not found",
            id
        );
        id
    }

    pub fn active_project(&self) -> &Project {
        let id = self.active_project_id();
        self.find_project(&id).expect("active project not found")
    }

    pub fn action_context(&self) -> ActionContext {
        ActionContext {
            project_id: self.active_project_id(),
        }
    }

    pub fn context_project(&self, ctx: &ActionContext) -> &Project {
        self.find_project(&ctx.project_id)
            .unwrap_or_else(|| self.project())
    }

    pub fn context_project_mut(&mut self, ctx: &ActionContext) -> &mut Project {
        let id = ctx.project_id.clone();
        let has_project = self.find_project(&id).is_some();
        if has_project {
            self.find_project_mut(&id).unwrap()
        } else {
            self.project_mut()
        }
    }

    pub fn visible_swimlanes(&self) -> Vec<ProjectId> {
        if let Some(ref sidebar) = self.sidebar {
            if !sidebar.swimlanes.is_empty() {
                return sidebar
                    .swimlanes
                    .iter()
                    .filter(|id| self.find_project(id).is_some())
                    .cloned()
                    .collect();
            }
        }
        vec![self.focused_project.clone()]
    }

    pub fn focus_swimlane(&mut self, lane: usize) {
        let Some(target_id) = self.visible_swimlanes().get(lane).cloned() else {
            return;
        };
        let column = self.active_project().cursor.column;
        self.focused_swimlane = lane;
        if let Some(project) = self.find_project_mut(&target_id) {
            project.cursor.column = column;
            project.clamp_row();
        }
    }

    pub fn visible_swimlane_count(&self) -> usize {
        if let Some(ref sidebar) = self.sidebar {
            if !sidebar.swimlanes.is_empty() {
                return sidebar
                    .swimlanes
                    .iter()
                    .filter(|id| self.find_project(id).is_some())
                    .count();
            }
        }
        1
    }

    pub fn card_size(&self) -> CardSize {
        match self.visible_swimlane_count() {
            n if n >= 3 => CardSize::Medium,
            _ => CardSize::Full,
        }
    }

    pub fn show_message(&mut self, msg: impl Into<String>, kind: MessageKind) {
        self.show_message_for(msg, kind, MESSAGE_TTL);
    }

    pub fn show_message_for(&mut self, msg: impl Into<String>, kind: MessageKind, ttl: Duration) {
        self.message = Some(StatusMessage {
            text: msg.into(),
            kind,
            expires_at: Instant::now() + ttl,
        });
    }

    /// Returns whether the status bar changed.
    pub fn report_renumbered_issue(&mut self) -> bool {
        let renumbered = self
            .projects
            .iter_mut()
            .filter_map(|project| project.renumbered_issue.take())
            .last();
        let Some((old_id, new_id)) = renumbered else {
            return false;
        };
        self.set_warning(format!(
            "{old_id} was taken by another command, so the new issue is {new_id}"
        ));
        true
    }

    /// The status bar message, until it expires or is cleared.
    pub fn message(&self) -> Option<(&str, MessageKind)> {
        self.message
            .as_ref()
            .map(|message| (message.text.as_str(), message.kind))
    }

    pub fn clear_message(&mut self) {
        self.message = None;
    }

    /// Why a board isn't saved, while its last save failed. The status bar
    /// shows it ahead of `message()`, so nothing that sets or clears a
    /// message can hide it.
    pub fn save_warning(&self) -> Option<String> {
        let mut warnings = self.projects.iter().filter_map(Project::save_warning);
        let first = warnings.next()?;
        let others = warnings.count();
        if others == 0 {
            return Some(first.to_string());
        }
        let unsaved = count_of(others + 1, "board");
        Some(format!("{first} ({unsaved} unsaved)"))
    }

    pub fn board_unsaved(&self, id: &ProjectId) -> bool {
        self.find_project(id)
            .is_some_and(|project| project.save_warning().is_some())
    }

    /// Fold a backup worker report in. A new failure from a real check goes
    /// to the status bar (unless the manual result already says so) and to
    /// `.bork/errors.log` of every loaded project not opted out; the
    /// startup baseline and routine successes stay silent. A changed list of
    /// skipped no-remote repos is warned about once (and always in a manual
    /// result). Returns whether to redraw.
    pub fn apply_backup_report(&mut self, report: crate::backup::schedule::Report) -> bool {
        use crate::backup::schedule;

        let mut redraw = false;
        // Only a working backup says what it skipped; a failure or Off
        // period keeps the last list, so the next success doesn't re-warn.
        let mut skipped_warning = None;
        if matches!(report.indicator, schedule::BackupIndicator::Ok { .. }) {
            skipped_warning =
                schedule::local_only_warning(&self.backup_local_only, &report.local_only_repos);
            self.backup_local_only = report.local_only_repos.clone();
        }
        // An unwritable backup.json stays unwritable and keeps the run due,
        // so only a changed warning is logged (and flashed by a scheduled run).
        let new_status_warning = report
            .status_warning
            .as_ref()
            .filter(|w| self.backup_status_warning.as_ref() != Some(*w))
            .cloned();
        if let Some(warning) = &new_status_warning {
            self.log_backup_error(format!("backup: {warning}"));
            self.backup_status_warning = Some(warning.clone());
        }
        if let Some(check) = &report.manual {
            self.finish_manual_backup();
            let (message, is_error) = schedule::manual_message(check);
            let mut notes = Vec::new();
            if !report.local_only_repos.is_empty() {
                notes.push(schedule::local_only_summary(&report.local_only_repos));
            }
            if let Some(warning) = &report.status_warning {
                let mut chars = warning.chars();
                let first = chars.next().map(|c| c.to_uppercase().to_string());
                notes.push(format!("{}{}", first.unwrap_or_default(), chars.as_str()));
            }
            if is_error {
                self.set_error(message);
            } else if notes.is_empty() {
                self.set_message(message);
            } else {
                self.set_warning(format!("{message}. {}", notes.join(". ")));
            }
            redraw = true;
        } else if let Some(warning) = new_status_warning {
            self.set_warning(format!("Backup done, but {warning}"));
            redraw = true;
        } else if let Some(warning) = skipped_warning {
            self.set_warning(warning);
            redraw = true;
        }
        let failure = if report.baseline {
            None
        } else {
            schedule::failure_to_report(&self.backup, &report.indicator)
        };
        if let Some(error) = failure {
            self.log_backup_error(format!("backup failed: {error}"));
            if report.manual.is_none() {
                self.set_error(format!("Backup failed: {error}"));
            }
            redraw = true;
        }
        if self.backup != report.indicator {
            self.backup = report.indicator;
            redraw = true;
        }
        redraw |= self.refresh_backup_warning(unix_now());
        redraw
    }

    /// Append a backup problem to `.bork/errors.log` of each loaded project
    /// that isn't opted out. An unreadable config may be the failure
    /// itself, so only projects that are definitely off are skipped.
    fn log_backup_error(&self, line: String) {
        for project in &self.projects {
            let root = &project.config.project_root;
            if !matches!(crate::backup::config::project_enabled(root), Ok(false)) {
                crate::config::append_error_log(root, std::slice::from_ref(&line));
            }
        }
    }

    /// Recompute the header's backup warning for `now` (the 48h warning
    /// depends on the clock). Returns whether it changed.
    pub fn refresh_backup_warning(&mut self, now: u64) -> bool {
        let warning = crate::backup::schedule::warning_text(&self.backup, now);
        if warning == self.backup_warning {
            return false;
        }
        self.backup_warning = warning;
        true
    }

    /// Release a pending "back up now" and its spinner, if any.
    fn finish_manual_backup(&mut self) {
        if self.backup_manual_pending {
            self.backup_manual_pending = false;
            self.end_busy();
        }
    }

    /// The backup worker thread is gone (it panicked): release a pending
    /// "back up now" and say so, since no more reports will come.
    pub fn backup_worker_stopped(&mut self) {
        self.finish_manual_backup();
        self.set_error(crate::backup::schedule::WORKER_STOPPED);
    }

    pub fn set_message(&mut self, msg: impl Into<String>) {
        self.show_message(msg, MessageKind::Info);
    }

    pub fn set_warning(&mut self, msg: impl Into<String>) {
        self.show_message(msg, MessageKind::Warning);
    }

    pub fn set_error(&mut self, msg: impl Into<String>) {
        self.show_message(msg, MessageKind::Error);
    }

    pub fn clear_expired_message(&mut self) -> bool {
        let expired = self
            .message
            .as_ref()
            .is_some_and(|message| Instant::now() >= message.expires_at);
        if expired {
            self.message = None;
        }
        expired
    }

    /// Increment the busy counter and start (or extend) the spinner's
    /// minimum-visible window. Use this instead of mutating `busy_count`
    /// directly so quick actions still show the spinner long enough to
    /// register visually.
    pub fn begin_busy(&mut self) {
        self.show_spinner();
        self.busy_count += 1;
    }

    pub fn end_busy(&mut self) {
        self.busy_count = self.busy_count.saturating_sub(1);
    }

    fn show_spinner(&mut self) {
        if !self.is_busy() && self.busy_visible_since.is_none() {
            self.busy_visible_since = Some(Instant::now());
        }
    }

    fn is_busy(&self) -> bool {
        self.busy_count > 0 || !self.launches.is_empty()
    }

    /// Record a launch about to start. False when the issue is already
    /// launching or its session is being reset, and the caller must not
    /// start one.
    pub fn begin_launch(&mut self, key: LaunchKey, popup_title: String, open_popup: bool) -> bool {
        if self.launches.contains_key(&key) || self.session_resets.contains(&key) {
            return false;
        }
        self.show_spinner();
        self.launches.insert(
            key,
            Launch::Running {
                popup_title,
                open_popup,
            },
        );
        true
    }

    pub fn invalidate_launch(&mut self, project_id: &ProjectId, issue_id: &str) {
        if let Some(launch) = self.launches.get_mut(&LaunchKey::new(project_id, issue_id)) {
            *launch = Launch::Invalidated;
        }
    }

    pub fn finish_launch(&mut self, key: &LaunchKey) -> Option<Launch> {
        self.launches.remove(key)
    }

    pub fn is_launching(&self, key: &LaunchKey) -> bool {
        self.launches.contains_key(key)
    }

    pub fn github_loading_visible(&self) -> bool {
        self.visible_swimlanes().iter().any(|id| {
            self.find_project(id)
                .is_some_and(|project| project.live.github_fetching())
        })
    }

    /// Whether the spinner should currently be drawn. True while any
    /// background action is in flight, and for at least `BUSY_MIN_VISIBLE`
    /// after the last one finishes.
    pub fn is_busy_visible(&self) -> bool {
        if self.is_busy() {
            return true;
        }
        match self.busy_visible_since {
            Some(started) => started.elapsed() < BUSY_MIN_VISIBLE,
            None => false,
        }
    }

    /// Clear the busy-visible window if its minimum has elapsed and no
    /// new work is in flight. Returns `true` if state changed (and the UI
    /// should redraw to hide the spinner).
    pub fn tick_busy_visibility(&mut self) -> bool {
        if !self.is_busy() {
            if let Some(started) = self.busy_visible_since {
                if started.elapsed() >= BUSY_MIN_VISIBLE {
                    self.busy_visible_since = None;
                    return true;
                }
            }
        }
        false
    }

    /// Dot-matrix "Pillar Sweep" spinner: a 3-wide block of filled dots
    /// sweeps left-to-right across 5 cells, then trails off. Each entry
    /// is `true` for a filled dot, `false` for an empty dot. Renderers
    /// draw filled and empty dots in different styles for the two-tone
    /// dot-matrix look.
    pub fn spinner_frame(&self) -> [bool; 5] {
        const FRAMES: [[bool; 5]; 8] = [
            [true, false, false, false, false],
            [true, true, false, false, false],
            [true, true, true, false, false],
            [false, true, true, true, false],
            [false, false, true, true, true],
            [false, false, false, true, true],
            [false, false, false, false, true],
            [false, false, false, false, false],
        ];
        // Tick runs at 50ms; advance one frame every 2 ticks (~10 fps).
        FRAMES[(self.spinner_tick / 2) % FRAMES.len()]
    }

    pub fn open_dialog(&mut self, ctx: &ActionContext) {
        self.open_dialog_in_column(Column::Todo, ctx);
    }

    pub fn open_dialog_in_column(&mut self, column: Column, ctx: &ActionContext) {
        let p = self.context_project(ctx);
        let github_available = p.can_browse_github();
        let mut state = DialogState::new(
            p.default_agent(),
            crate::ops::default_agent_mode(&p.config, p.default_agent()),
            p.available_agents.clone(),
            self.tools.linear,
            github_available,
        );
        state.target_column = Some(column);
        self.overlay = Overlay::Dialog(Box::new(state));
    }

    /// `lost_sessions` is filled in afterwards by `handler::open_edit_dialog`.
    pub fn open_edit_dialog(&mut self, issue: &Issue, _index: usize, ctx: &ActionContext) {
        let p = self.context_project(ctx);
        let github_available = p.can_browse_github() || issue.has_pr();
        let dialog = DialogState::from_issue(
            issue,
            p.available_agents.clone(),
            self.tools.linear,
            github_available,
        );
        self.overlay = Overlay::Dialog(Box::new(dialog));
    }

    pub fn open_prune_dialog(&mut self, ctx: &ActionContext) {
        let candidates = crate::prune::scan_candidates(self.context_project(ctx));
        if candidates.is_empty() {
            self.set_message("No worktrees to prune");
            return;
        }
        self.overlay =
            Overlay::PruneDialog(PruneDialogState::new(ctx.project_id.clone(), candidates));
    }

    /// Open the picker to create a card from what is picked.
    pub fn open_import_picker(&mut self, ctx: &ActionContext) {
        if self.choose_picker_tab(true, ctx) {
            self.show_picker(PickerPurpose::Import);
        }
    }

    /// Open the picker over the issue dialog on `tab`, to attach what is
    /// picked to it. Falls back to the first tab that has something to pick.
    pub fn open_attach_picker(&mut self, tab: ImportSource, ctx: &ActionContext) {
        let Overlay::Dialog(dialog) = &self.overlay else {
            return;
        };
        let projects_allowed = dialog.kind.links_linear_projects();
        self.picker_tab = tab;
        if !self.choose_picker_tab(projects_allowed, ctx) {
            return;
        }
        if let Some(dialog) = self.take_dialog() {
            self.show_picker(PickerPurpose::Attach(dialog));
        }
    }

    /// Keep the remembered tab when it has something to pick, else move to
    /// the first that does. False, with a warning, when none does.
    fn choose_picker_tab(&mut self, projects_allowed: bool, ctx: &ActionContext) -> bool {
        let project = self.context_project(ctx);
        let tabs = Self::picker_tabs_for(project, projects_allowed);
        let Some(&first_tab) = tabs.first() else {
            if self.tools.linear {
                self.set_warning("No issues loaded yet");
            } else {
                self.set_warning("No import sources available");
            }
            return false;
        };
        if !tabs.contains(&self.picker_tab) {
            self.picker_tab = first_tab;
        }
        true
    }

    fn show_picker(&mut self, purpose: PickerPurpose) {
        self.message = None;
        self.overlay = Overlay::ImportPicker(LinearPickerState {
            search: String::new(),
            selected: 0,
            purpose,
        });
    }

    pub fn filtered_linear_issues(&self) -> Vec<&LinearIssue> {
        let Some(picker) = self.import_picker() else {
            return Vec::new();
        };
        self.active_project().filtered_linear_issues(picker)
    }

    pub fn filtered_linear_projects(&self) -> Vec<&LinearProject> {
        let Some(picker) = self.import_picker() else {
            return Vec::new();
        };
        self.active_project().filtered_linear_projects(picker)
    }

    /// Tabs the open picker can show, in display order.
    pub fn picker_tabs(&self) -> Vec<ImportSource> {
        let Some(picker) = self.import_picker() else {
            return Vec::new();
        };
        let projects_allowed = match &picker.purpose {
            PickerPurpose::Import => true,
            PickerPurpose::Attach(dialog) => dialog.kind.links_linear_projects(),
        };
        Self::picker_tabs_for(self.active_project(), projects_allowed)
    }

    /// Sources with something to pick. Projects can only be attached from an
    /// orchestrator's dialog, since only orchestrators carry project links.
    fn picker_tabs_for(project: &Project, projects_allowed: bool) -> Vec<ImportSource> {
        let mut tabs = Vec::new();
        if !project.live.linear_issues.is_empty() {
            tabs.push(ImportSource::Linear);
        }
        if projects_allowed && !project.live.linear_projects.is_empty() {
            tabs.push(ImportSource::LinearProject);
        }
        if project.can_browse_github() {
            tabs.push(ImportSource::GitHub);
        }
        tabs
    }

    pub fn filtered_github_prs(&self) -> Vec<GithubPickerEntry<'_>> {
        let Some(picker) = self.import_picker() else {
            return Vec::new();
        };
        let project = self.active_project();
        let mut prs = project.filtered_github_prs(picker);
        if let PickerPurpose::Attach(dialog) = &picker.purpose {
            let mut attached: HashSet<u32> = dialog.github_prs.iter().map(|pr| pr.number).collect();
            if let Some(stack) = project
                .live
                .github_stacks
                .iter()
                .find(|stack| Some(stack.number) == dialog.github_stack)
            {
                attached.extend(stack.pull_requests.iter().map(|pr| pr.number));
            }
            // Stable, so each group keeps the newest-first order.
            prs.sort_by_key(|pr| !attached.contains(&pr.number));
        }
        prs
    }

    pub fn focus_github_picker_pr(&mut self, number: u32) {
        let selected = self
            .filtered_github_prs()
            .iter()
            .position(|pr| pr.number == number);
        if let (Some(picker), Some(selected)) = (self.import_picker_mut(), selected) {
            picker.selected = selected;
        }
    }

    pub fn start_search(&mut self) {
        self.overlay = Overlay::Search;
    }

    /// The board search as typed. It is the same on every project.
    pub fn search_query(&self) -> &str {
        self.projects
            .first()
            .map_or("", |project| project.filter.query())
    }

    /// Set the board search. A search filters every swimlane and stays on
    /// when switching project, so every project gets it.
    pub fn set_search_query(&mut self, query: &str) {
        for project in &mut self.projects {
            project.filter.set_query(query);
        }
    }

    fn drop_search_query(&mut self) {
        self.set_search_query("");
        for project in &mut self.projects {
            project.clamp_all_rows();
            project.leave_collapsed_done();
        }
    }

    /// Search for what was typed and put the cursor on the first match.
    fn search_for(&mut self, query: &str, ctx: &ActionContext) {
        self.set_search_query(query);
        let p = self.context_project_mut(ctx);
        p.clamp_all_rows();
        p.focus_first_match();
    }

    pub fn search_push_char(&mut self, c: char, ctx: &ActionContext) {
        let mut query = self.search_query().to_string();
        query.push(c);
        self.search_for(&query, ctx);
    }

    pub fn search_delete_char(&mut self, ctx: &ActionContext) {
        let mut query = self.search_query().to_string();
        if query.pop().is_none() {
            self.cancel_search();
            return;
        }
        self.search_for(&query, ctx);
        if query.is_empty() {
            self.drop_search_query();
        }
    }

    pub fn cancel_search(&mut self) {
        self.drop_search_query();
        self.close_overlay();
    }

    pub fn clear_search(&mut self, ctx: &ActionContext) {
        if !self.active_project().marked_issues.is_empty() {
            self.context_project_mut(ctx).clear_marks();
            return;
        }
        // Esc peels off one active board filter at a time.
        if self.active_project().filter.linked_to.is_some() {
            self.clear_link_filter(ctx);
            return;
        }
        if self.attention_filter_active() {
            self.set_attention_filter(false);
            return;
        }
        self.drop_search_query();
    }

    pub fn has_active_search(&self) -> bool {
        !self.search_query().is_empty()
    }

    /// Toggle the board filter to the selected issue's connected link component.
    /// Pressing it again on a filtered board clears the filter.
    pub fn toggle_link_filter(&mut self, ctx: &ActionContext) {
        if self.context_project(ctx).filter.linked_to.is_some() {
            self.clear_link_filter(ctx);
            return;
        }
        let anchor = match self.context_project(ctx).selected_issue() {
            Some(issue) if issue.has_links() => issue.id.clone(),
            Some(_) => {
                self.set_warning("Issue has no links to filter by");
                return;
            }
            None => return,
        };
        self.context_project_mut(ctx)
            .keep_selected_issue(|project| project.filter.linked_to = Some(anchor));
    }

    /// Cards that need you across the visible swimlanes only.
    pub fn visible_attention_count(&self) -> usize {
        self.visible_swimlanes()
            .iter()
            .filter_map(|id| self.find_project(id))
            .map(|project| project.attention_count())
            .sum()
    }

    /// Unread agent replies across the visible swimlanes.
    pub fn visible_unread_count(&self) -> usize {
        self.visible_swimlanes()
            .iter()
            .filter_map(|id| self.find_project(id))
            .map(|project| project.unread_count())
            .sum()
    }

    pub fn attention_filter_active(&self) -> bool {
        self.visible_swimlanes().iter().any(|id| {
            self.find_project(id)
                .is_some_and(|project| project.filter.needs_you)
        })
    }

    /// Toggle the board filter to cards that need you on every visible
    /// swimlane. Refuses to switch on when nothing visible needs you: an
    /// empty board reads as data loss.
    pub fn toggle_attention_filter(&mut self) {
        if self.attention_filter_active() {
            self.set_attention_filter(false);
            return;
        }
        if self.visible_attention_count() == 0 {
            self.set_message("Nothing needs you right now");
            return;
        }
        self.set_attention_filter(true);
    }

    fn set_attention_filter(&mut self, on: bool) {
        for id in self.visible_swimlanes() {
            if let Some(project) = self.find_project_mut(&id) {
                project.keep_selected_issue(|project| project.filter.needs_you = on);
            }
        }
    }

    /// Applies to every board, so swimlanes stay aligned.
    pub fn toggle_collapse_done(&mut self) {
        let collapse = !self.active_project().filter.collapse_done;
        for project in &mut self.projects {
            project.filter.collapse_done = collapse;
            project.leave_collapsed_done();
        }
        if collapse && self.has_active_search() {
            self.set_message("Done collapses once the search is cleared");
        }
    }

    pub fn clear_link_filter(&mut self, ctx: &ActionContext) {
        self.context_project_mut(ctx)
            .keep_selected_issue(|project| project.filter.linked_to = None);
    }

    pub fn open_link_picker(&mut self, ctx: &ActionContext) {
        let Some(issue) = self.context_project(ctx).selected_issue() else {
            return;
        };
        let anchor_id = issue.id.clone();
        self.overlay = Overlay::LinkPicker(LinkPickerState {
            anchor_id,
            search: String::new(),
            selected: 0,
        });
    }

    /// Candidate issues for the link picker: every other issue in the anchor's
    /// project, filtered by the picker search (matches id or title).
    pub fn link_picker_candidates(&self) -> Vec<(String, String, bool)> {
        let Some(picker) = self.link_picker() else {
            return Vec::new();
        };
        let project = self.active_project();
        let anchor = project
            .issues
            .iter()
            .find(|i| i.id.eq_ignore_ascii_case(&picker.anchor_id));
        let query = picker.search.to_lowercase();
        project
            .issues
            .iter()
            .filter(|i| !i.id.eq_ignore_ascii_case(&picker.anchor_id))
            .filter(|i| {
                query.is_empty()
                    || i.id.to_lowercase().contains(&query)
                    || i.title.to_lowercase().contains(&query)
            })
            .map(|i| {
                let linked = anchor.is_some_and(|a| a.is_linked_to(&i.id));
                (i.id.clone(), i.title.clone(), linked)
            })
            .collect()
    }

    pub fn link_picker_move_down(&mut self) {
        let count = self.link_picker_candidates().len();
        if let Some(picker) = self.link_picker_mut() {
            if picker.selected + 1 < count {
                picker.selected += 1;
            }
        }
    }

    pub fn link_picker_move_up(&mut self) {
        if let Some(picker) = self.link_picker_mut() {
            picker.selected = picker.selected.saturating_sub(1);
        }
    }

    pub fn link_picker_push_char(&mut self, c: char) {
        if let Some(picker) = self.link_picker_mut() {
            picker.search.push(c);
            picker.selected = 0;
        }
    }

    pub fn link_picker_delete_char(&mut self) {
        if let Some(picker) = self.link_picker_mut() {
            picker.search.pop();
            picker.selected = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::test_support::{
        test_app, test_config, test_config_named, test_issue, test_issue_titled, test_linear_issue,
        test_pr, test_project,
    };
    use crate::types::{AgentKind, IssueKind, MergeQueueState, PrState, PrStatus};

    mod event_hooks;

    #[test]
    fn background_project_uses_its_own_agent_allowlist() {
        let mut app = test_app(Vec::new());
        let focused_agents = app.project().available_agents.clone();
        let mut config = test_config_named("background");
        config.agents_allowlist = Some(Vec::new());

        app.add_background_project(config, AppState::default());

        assert!(app.projects[1].available_agents.is_empty());
        assert_eq!(app.project().available_agents, focused_agents);
    }

    #[test]
    fn reload_config_refreshes_agent_preferences() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join(".bork");
        std::fs::create_dir(&config_dir).unwrap();
        let mut config = test_config();
        config.project_root = root.path().to_path_buf();
        let mut project = Project::new(config, AppState::default());
        project.available_agents = AgentKind::ALL.to_vec();
        std::fs::write(
            config_dir.join("config.toml"),
            "agents = []\ndefault_agent = \"claude\"\nagent_mode = \"build\"\n",
        )
        .unwrap();

        project.reload_config();

        assert!(project.available_agents.is_empty());
        assert_eq!(project.config.agent_kind, AgentKind::Claude);
        assert_eq!(
            project.config.agent_mode,
            Some(crate::types::AgentMode::Build)
        );
    }

    #[test]
    fn stack_attachment_merges_with_external_edits() {
        let base = Issue::new("bork-1", "Before", Column::Todo, AgentKind::Codex);
        let mut memory = base.clone();
        memory.title = "Local edit".into();
        let mut file = base.clone();
        file.github_stack = Some(42);
        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.title, "Local edit");
        assert_eq!(memory.github_stack, Some(42));
        let encoded = serde_json::to_string(&memory).unwrap();
        assert_eq!(
            serde_json::from_str::<Issue>(&encoded)
                .unwrap()
                .github_stack,
            Some(42)
        );
        let legacy = serde_json::to_string(&base).unwrap();
        assert!(!legacy.contains("github_stack"));
        assert_eq!(
            serde_json::from_str::<Issue>(&legacy).unwrap().github_stack,
            None
        );
        // A stack is a PR link, so becoming an orchestrator keeps it.
        let _ = memory.set_kind(IssueKind::Orchestrator, true);
        assert_eq!(memory.github_stack, Some(42));
    }

    /// The cards `column` shows while searching for `query`.
    fn searched<'a>(app: &'a mut App, column: Column, query: &str) -> Vec<(usize, &'a Issue)> {
        app.set_search_query(query);
        app.project().issues_in_column(column)
    }

    fn issue_linked_to_pr(id: &str, number: u32, source: Option<PrImportSource>) -> Issue {
        let mut issue = test_issue(id, Column::CodeReview);
        issue.github_pr_links.push(LinkedGithubPr {
            number,
            imported: source.is_some(),
            import_source: source,
        });
        issue
    }

    fn attention_of(app: &App) -> Option<Attention> {
        app.project().attention_for(&app.project().issues[0])
    }

    #[test]
    fn own_approved_green_pr_is_ready_to_merge() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        app.project_mut().live.user_prs = vec![test_pr(7, "feature")];

        assert_eq!(attention_of(&app), Some(Attention::ReadyToMerge));
    }

    fn own_pr_in_queue(state: MergeQueueState) -> PrStatus {
        let mut pr = test_pr(7, "feature");
        pr.merge_queue = Some(state);
        pr
    }

    #[test]
    fn queue_state_shows_on_the_card_and_only_failures_need_you() {
        for (state, count) in [
            (MergeQueueState::Queued, 0),
            (MergeQueueState::Testing, 0),
            (MergeQueueState::Failed, 1),
            (MergeQueueState::Cancelled, 1),
        ] {
            let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
            app.project_mut().live.user_prs = vec![own_pr_in_queue(state)];

            assert_eq!(
                attention_of(&app),
                Some(Attention::Queue(state)),
                "{state:?}"
            );
            assert_eq!(app.project().attention_count(), count, "{state:?}");
        }
    }

    #[test]
    fn queue_state_outranks_ci_review_and_merge_state() {
        // Trunk's own check is in the rollup: pending while testing, red once
        // the run fails. Neither is owner work while the queue holds the PR.
        for state in [MergeQueueState::Testing, MergeQueueState::Failed] {
            let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
            let mut pr = own_pr_in_queue(state);
            pr.checks = Some(ChecksStatus::Failure);
            pr.review = Some(ReviewDecision::ChangesRequested);
            pr.merge_blocker = Some(MergeBlocker::Conflicts);
            app.project_mut().live.user_prs = vec![pr];

            assert_eq!(
                attention_of(&app),
                Some(Attention::Queue(state)),
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_failed_queue_run_passes_the_attention_filter() {
        let mut app = test_app(vec![
            issue_linked_to_pr("bork-1", 7, None),
            test_issue("bork-2", Column::CodeReview),
        ]);
        app.project_mut().live.user_prs = vec![own_pr_in_queue(MergeQueueState::Failed)];
        app.project_mut().filter.needs_you = true;

        let visible = app.project().issues_in_column(Column::CodeReview);

        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].1.id, "bork-1");
    }

    #[test]
    fn queue_state_is_ignored_on_drafts_closed_and_merged_prs() {
        for (is_draft, state) in [
            (true, PrState::Open),
            (false, PrState::Closed),
            (false, PrState::Merged),
        ] {
            let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
            let mut pr = own_pr_in_queue(MergeQueueState::Failed);
            pr.is_draft = is_draft;
            pr.state = state;
            app.project_mut().live.user_prs = vec![pr];

            assert_eq!(attention_of(&app), None, "{state:?} draft={is_draft}");
        }
    }

    #[test]
    fn someone_elses_failed_queue_run_does_not_nag() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        app.project_mut()
            .live
            .pr_statuses_by_number
            .insert(7, own_pr_in_queue(MergeQueueState::Failed));

        assert_eq!(attention_of(&app), None);
        assert_eq!(app.project().attention_count(), 0);
    }

    #[test]
    fn a_blocked_agent_outranks_a_failed_queue_run() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        app.project_mut().live.user_prs = vec![own_pr_in_queue(MergeQueueState::Failed)];
        set_agent_status(&mut app, "bork-bork-1", AgentStatus::WaitingPermission);

        assert_eq!(attention_of(&app), Some(Attention::AgentApproval));
    }

    #[test]
    fn approval_with_pending_checks_is_not_actionable_yet() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.checks = Some(ChecksStatus::Pending);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), None);
    }

    #[test]
    fn red_checks_need_fixing_even_when_approved() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.checks = Some(ChecksStatus::Failure);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), Some(Attention::ChecksFailing));
    }

    #[test]
    fn changes_requested_need_changes() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.review = Some(ReviewDecision::ChangesRequested);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), Some(Attention::ChangesRequested));
    }

    #[test]
    fn changes_requested_with_erroring_checks_names_both() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.review = Some(ReviewDecision::ChangesRequested);
        pr.checks = Some(ChecksStatus::Error);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), Some(Attention::ChecksAndChanges));
        assert_eq!(app.project().attention_count(), 1);
    }

    #[test]
    fn a_draft_never_demands_attention() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.is_draft = true;
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), None);
    }

    #[test]
    fn someone_elses_pr_is_not_my_merge_button() {
        // Linked but not in user_prs: watching a colleague's PR must not nag.
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        app.project_mut()
            .live
            .pr_statuses_by_number
            .insert(7, test_pr(7, "feature"));

        assert_eq!(attention_of(&app), None);
    }

    #[test]
    fn a_review_card_awaiting_first_review_is_ordinary_workload() {
        let mut app = test_app(vec![issue_linked_to_pr(
            "bork-1",
            7,
            Some(PrImportSource::ReviewRequested),
        )]);
        app.project_mut().live.review_requested_prs = vec![test_pr(7, "feature")];

        assert_eq!(attention_of(&app), None);
    }

    #[test]
    fn a_blocked_pr_without_a_review_decision_still_surfaces() {
        // reviewDecision is null when no review is required, so the blocker
        // (an unresolved conversation, say) is the owner's alone.
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.review = None;
        pr.merge_blocker = Some(MergeBlocker::Blocked);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), Some(Attention::Blocked));
    }

    #[test]
    fn a_pr_awaiting_required_review_stays_quiet() {
        // REVIEW_REQUIRED waits on reviewers, not on the owner.
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.review = Some(ReviewDecision::ReviewRequired);
        pr.merge_blocker = Some(MergeBlocker::Blocked);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), None);
    }

    #[test]
    fn a_blocked_merge_is_not_ready() {
        // Approved and green, yet the merge button is dead — an unresolved
        // conversation, say. Calling that "ready" sends the user to a wall.
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.merge_blocker = Some(MergeBlocker::Blocked);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), Some(Attention::Blocked));
    }

    #[test]
    fn a_conflicting_branch_asks_for_a_rebase() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.merge_blocker = Some(MergeBlocker::Conflicts);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), Some(Attention::NeedsRebase));
    }

    #[test]
    fn a_conflict_surfaces_before_review_or_checks_settle() {
        // Actions does not run pull_request workflows while a PR conflicts,
        // so its checks can sit pending until the rebase.
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.review = Some(ReviewDecision::ReviewRequired);
        pr.checks = Some(ChecksStatus::Pending);
        pr.merge_blocker = Some(MergeBlocker::Conflicts);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), Some(Attention::NeedsRebase));
    }

    #[test]
    fn red_checks_outrank_a_conflict() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.checks = Some(ChecksStatus::Failure);
        pr.merge_blocker = Some(MergeBlocker::Conflicts);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), Some(Attention::ChecksFailing));
    }

    #[test]
    fn a_branch_behind_its_base_without_a_merge_queue_needs_an_update() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.merge_blocker = Some(MergeBlocker::Behind);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), Some(Attention::NeedsUpdate));
    }

    #[test]
    fn a_merge_state_github_is_still_computing_stays_quiet() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.merge_blocker = Some(MergeBlocker::Computing);
        app.project_mut().live.user_prs = vec![pr];

        assert_eq!(attention_of(&app), None);
    }

    #[test]
    fn attention_filter_hides_quiet_cards() {
        let mut app = test_app(vec![
            issue_linked_to_pr("bork-1", 7, None),
            issue_linked_to_pr("bork-2", 8, None),
        ]);
        app.project_mut().live.user_prs = vec![test_pr(7, "feature")];
        app.project_mut().filter.needs_you = true;

        let visible = app.project().issues_in_column(Column::CodeReview);

        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].1.id, "bork-1");
    }

    #[test]
    fn attention_filter_refuses_an_all_quiet_board() {
        // Turning it on with nothing actionable would blank the board, which
        // reads as data loss rather than good news.
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);

        app.toggle_attention_filter();

        assert!(!app.project().filter.needs_you);
    }

    #[test]
    fn attention_filter_toggle_keeps_the_selected_issue() {
        let mut app = test_app(vec![
            issue_linked_to_pr("bork-1", 8, None),
            issue_linked_to_pr("bork-2", 7, None),
            issue_linked_to_pr("bork-3", 8, None),
            issue_linked_to_pr("bork-4", 7, None),
        ]);
        app.project_mut().live.user_prs = vec![test_pr(7, "feature")];
        let column = Column::CodeReview.index();
        app.project_mut().cursor.column = Column::CodeReview;
        app.project_mut().cursor.rows[column] = 3;
        let selected = |app: &App| app.project().selected_issue().unwrap().id.clone();
        assert_eq!(selected(&app), "bork-4");

        app.toggle_attention_filter();
        assert_eq!(selected(&app), "bork-4");

        app.project_mut().move_selection_up();
        assert_eq!(selected(&app), "bork-2");

        app.toggle_attention_filter();
        assert!(!app.project().filter.needs_you);
        assert_eq!(selected(&app), "bork-2");
    }

    #[test]
    fn attention_filter_toggle_keeps_quiet_swimlanes_filtered() {
        let (mut app, ids) = attention_app(&["alpha", "beta"]);
        app.find_project_mut(&ids[0]).unwrap().live.user_prs = vec![test_pr(7, "feature")];
        app.sidebar.as_mut().unwrap().swimlanes = vec![ids[0].clone(), ids[1].clone()];

        app.toggle_attention_filter();

        assert!(app.find_project(&ids[0]).unwrap().filter.needs_you);
        assert!(app.find_project(&ids[1]).unwrap().filter.needs_you);
    }

    #[test]
    fn esc_peels_the_attention_filter() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        app.project_mut().live.user_prs = vec![test_pr(7, "feature")];
        let ctx = app.action_context();
        app.toggle_attention_filter();
        assert!(app.project().filter.needs_you);

        app.clear_search(&ctx);

        assert!(!app.project().filter.needs_you);
    }

    fn attention_app(names: &[&str]) -> (App, Vec<ProjectId>) {
        let state = |name: &str| AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![issue_linked_to_pr(&format!("{name}-1"), 7, None)],
        };
        let mut app = App::new(test_config_named(names[0]), state(names[0]));
        for name in &names[1..] {
            app.add_background_project(test_config_named(name), state(name));
        }
        app.enable_sidebar();
        let ids: Vec<ProjectId> = app.projects.iter().map(|project| project.id()).collect();
        (app, ids)
    }

    #[test]
    fn attention_count_and_filter_cover_only_visible_swimlanes() {
        let (mut app, ids) = attention_app(&["alpha", "beta", "gamma"]);
        for project in &mut app.projects {
            project.live.user_prs = vec![test_pr(7, "feature")];
        }
        app.sidebar.as_mut().unwrap().swimlanes = vec![ids[0].clone(), ids[1].clone()];

        assert_eq!(app.visible_attention_count(), 2);

        app.toggle_attention_filter();

        assert!(app.find_project(&ids[0]).unwrap().filter.needs_you);
        assert!(app.find_project(&ids[1]).unwrap().filter.needs_you);
        assert!(!app.find_project(&ids[2]).unwrap().filter.needs_you);
    }

    #[test]
    fn attention_filter_ignores_hidden_projects_that_need_you() {
        let (mut app, ids) = attention_app(&["alpha", "beta"]);
        app.find_project_mut(&ids[1]).unwrap().live.user_prs = vec![test_pr(7, "feature")];
        app.sidebar.as_mut().unwrap().swimlanes = vec![ids[0].clone()];

        assert_eq!(app.visible_attention_count(), 0);

        app.toggle_attention_filter();

        assert!(!app.attention_filter_active());
        assert!(!app.find_project(&ids[1]).unwrap().filter.needs_you);
    }

    fn header_text(app: &App) -> String {
        header_text_at(app, 100)
    }

    fn header_text_at(app: &App, width: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
        terminal
            .draw(|frame| crate::ui::status_bar::render_header(frame, app, frame.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn header_shows_backup_warnings_only() {
        use crate::backup::schedule::{BackupIndicator, OffReason};

        let mut app = test_app(Vec::new());
        for quiet in [
            BackupIndicator::Unknown,
            BackupIndicator::Off(OffReason::NoPath),
            BackupIndicator::Ok {
                last_success_at: Some(unix_now()),
            },
            BackupIndicator::Ok {
                last_success_at: None,
            },
        ] {
            app.backup = quiet;
            app.refresh_backup_warning(unix_now());
            assert!(!header_text(&app).contains("backup"));
        }

        app.backup = BackupIndicator::Ok {
            last_success_at: Some(unix_now() - 3 * 24 * 60 * 60),
        };
        app.refresh_backup_warning(unix_now());
        assert!(header_text(&app).contains("no backup in 3d (B to back up)"));

        app.backup = BackupIndicator::Failed {
            error: "tar failed".into(),
            last_success_at: Some(unix_now()),
        };
        app.refresh_backup_warning(unix_now());
        assert!(header_text(&app).contains("backup failed (B to retry)"));

        app.backup = BackupIndicator::Failed {
            error: "tar failed".into(),
            last_success_at: Some(unix_now() - 3 * 24 * 60 * 60),
        };
        app.refresh_backup_warning(unix_now());
        assert!(header_text(&app).contains("backup failed, none in 3d (B to retry)"));
    }

    fn backup_report(
        indicator: crate::backup::schedule::BackupIndicator,
        manual: Option<crate::backup::schedule::Check>,
        baseline: bool,
    ) -> crate::backup::schedule::Report {
        crate::backup::schedule::Report {
            indicator,
            manual,
            baseline,
            ..Default::default()
        }
    }

    fn backup_failure(error: &str) -> crate::backup::schedule::BackupIndicator {
        crate::backup::schedule::BackupIndicator::Failed {
            error: error.into(),
            last_success_at: Some(1),
        }
    }

    /// An app whose only project lives in a temp dir with backups enabled,
    /// so failures land in its errors.log.
    fn backup_app(dir: &std::path::Path) -> App {
        std::fs::create_dir_all(dir.join(".bork")).unwrap();
        std::fs::write(dir.join(".bork/config.toml"), "[backup]\nenabled = true\n").unwrap();
        let mut config = test_config();
        config.project_root = dir.to_path_buf();
        App::new(config, AppState::default())
    }

    fn error_log(dir: &std::path::Path) -> String {
        std::fs::read_to_string(crate::config::error_log_path(dir)).unwrap_or_default()
    }

    #[test]
    fn backup_failure_reports_once_until_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = backup_app(dir.path());

        assert!(app.apply_backup_report(backup_report(backup_failure("a"), None, false)));
        assert_eq!(
            app.message(),
            Some(("Backup failed: a", MessageKind::Error))
        );
        app.clear_message();

        // The hourly check failing the same way stays quiet.
        assert!(!app.apply_backup_report(backup_report(backup_failure("a"), None, false)));
        assert_eq!(app.message(), None);
        assert_eq!(error_log(dir.path()).matches("backup failed: a").count(), 1);

        app.apply_backup_report(backup_report(backup_failure("b"), None, false));
        assert_eq!(error_log(dir.path()).matches("backup failed: b").count(), 1);
    }

    #[test]
    fn unrecorded_status_is_a_warning_and_a_log_line() {
        use crate::backup::schedule::{BackupIndicator, Check, Report};

        let dir = tempfile::tempdir().unwrap();
        let mut app = backup_app(dir.path());

        assert!(app.apply_backup_report(Report {
            indicator: BackupIndicator::Ok {
                last_success_at: Some(1),
            },
            manual: Some(Check::Ran(Ok(Some(true)))),
            status_warning: Some("could not record backup status: disk full".into()),
            ..Default::default()
        }));

        assert_eq!(
            app.message(),
            Some((
                "Backup written. Could not record backup status: disk full",
                MessageKind::Warning
            ))
        );
        let logged = |dir: &std::path::Path| {
            error_log(dir)
                .matches("backup: could not record backup status: disk full")
                .count()
        };
        assert_eq!(logged(dir.path()), 1);

        // The hourly run hitting the same problem stays quiet.
        app.clear_message();
        let scheduled = Report {
            indicator: BackupIndicator::Ok {
                last_success_at: Some(1),
            },
            status_warning: Some("could not record backup status: disk full".into()),
            ..Default::default()
        };
        app.apply_backup_report(scheduled.clone());
        assert_eq!(app.message(), None);
        assert_eq!(logged(dir.path()), 1);

        // A changed problem from a scheduled run flashes and logs once.
        app.apply_backup_report(Report {
            status_warning: Some("could not record backup status: read-only".into()),
            ..scheduled
        });
        assert_eq!(
            app.message(),
            Some((
                "Backup done, but could not record backup status: read-only",
                MessageKind::Warning
            ))
        );
    }

    #[test]
    fn an_unreadable_project_config_still_gets_the_log_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".bork/config.toml")).unwrap();
        let mut config = test_config();
        config.project_root = dir.path().to_path_buf();
        let mut app = App::new(config, AppState::default());

        app.apply_backup_report(backup_report(backup_failure("reading config"), None, false));

        assert_eq!(
            error_log(dir.path())
                .matches("backup failed: reading config")
                .count(),
            1
        );
    }

    #[test]
    fn startup_baseline_does_not_re_report_an_old_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = backup_app(dir.path());

        assert!(app.apply_backup_report(backup_report(backup_failure("old"), None, true)));
        assert_eq!(app.backup, backup_failure("old"));
        assert_eq!(app.message(), None);
        assert_eq!(error_log(dir.path()), "");

        // The first real check failing the same way is not new either.
        app.apply_backup_report(backup_report(backup_failure("old"), None, false));
        assert_eq!(app.message(), None);
        assert_eq!(error_log(dir.path()), "");
    }

    #[test]
    fn skipped_repos_warn_once_per_change_and_in_manual_results() {
        use crate::backup::schedule::{BackupIndicator, Check, Report};

        let ok = BackupIndicator::Ok {
            last_success_at: Some(1),
        };
        let skipped = vec![std::path::PathBuf::from("/p/plans/scratch")];
        let mut app = test_app(Vec::new());

        app.apply_backup_report(Report {
            indicator: ok.clone(),
            local_only_repos: skipped.clone(),
            ..Default::default()
        });
        assert_eq!(
            app.message(),
            Some((
                "Backup skips 1 git repo with no remote: /p/plans/scratch",
                MessageKind::Warning
            ))
        );

        // The hourly check with the same list stays quiet.
        app.clear_message();
        app.apply_backup_report(Report {
            indicator: ok.clone(),
            local_only_repos: skipped.clone(),
            ..Default::default()
        });
        assert_eq!(app.message(), None);

        // A failure in between doesn't make the next success warn again.
        app.apply_backup_report(Report {
            indicator: BackupIndicator::Failed {
                error: "tar failed".into(),
                last_success_at: Some(1),
            },
            ..Default::default()
        });
        app.clear_message();
        app.apply_backup_report(Report {
            indicator: ok.clone(),
            local_only_repos: skipped.clone(),
            ..Default::default()
        });
        assert_eq!(app.message(), None);

        // `B` always says it.
        app.apply_backup_report(Report {
            indicator: ok,
            manual: Some(Check::Ran(Ok(Some(true)))),
            local_only_repos: skipped,
            ..Default::default()
        });
        assert_eq!(
            app.message(),
            Some((
                "Backup written. Backup skips 1 git repo with no remote: /p/plans/scratch",
                MessageKind::Warning
            ))
        );
    }

    #[test]
    fn a_stopped_backup_worker_releases_the_spinner() {
        let mut app = test_app(Vec::new());
        app.backup_manual_pending = true;
        app.begin_busy();

        app.backup_worker_stopped();

        assert!(!app.backup_manual_pending);
        assert_eq!(app.busy_count, 0);
        assert!(matches!(app.message(), Some((_, MessageKind::Error))));
    }

    #[test]
    fn manual_backup_releases_the_spinner_and_shows_the_result() {
        use crate::backup::schedule::{BackupIndicator, Check};

        let mut app = test_app(Vec::new());
        app.backup_manual_pending = true;
        app.begin_busy();

        app.apply_backup_report(backup_report(
            BackupIndicator::Ok {
                last_success_at: Some(1),
            },
            Some(Check::Ran(Ok(Some(true)))),
            false,
        ));
        assert!(!app.backup_manual_pending);
        assert_eq!(app.busy_count, 0);
        assert_eq!(app.message(), Some(("Backup written", MessageKind::Info)));

        // A manual failure shows the manual message, not a second flash.
        app.apply_backup_report(backup_report(
            backup_failure("tar failed"),
            Some(Check::Ran(Err("tar failed".into()))),
            false,
        ));
        assert_eq!(app.busy_count, 0);
        assert_eq!(
            app.message(),
            Some(("Backup failed: tar failed", MessageKind::Error))
        );
    }

    #[test]
    fn narrow_header_drops_the_backup_hint_before_the_title() {
        let mut app = test_app(Vec::new());
        app.backup = crate::backup::schedule::BackupIndicator::Failed {
            error: "x".into(),
            last_success_at: Some(unix_now()),
        };
        app.refresh_backup_warning(unix_now());
        let title = format!(" BORK - {} ", app.active_project().display_name());
        let full = " \u{26a0} backup failed (B to retry) ";
        let compact = " \u{26a0} backup failed ";

        let width = (title.chars().count() + compact.chars().count()) as u16;
        let text = header_text_at(&app, width);
        assert!(text.starts_with(&title), "{text:?}");
        assert!(text.ends_with(compact), "{text:?}");
        assert!(!text.contains("B to retry"));

        let wide = header_text_at(&app, (title.chars().count() + full.chars().count()) as u16);
        assert!(wide.starts_with(&title) && wide.ends_with(full), "{wide:?}");
    }

    fn footer_text(app: &App) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 1)).unwrap();
        terminal
            .draw(|frame| crate::ui::status_bar::render_footer(frame, app, frame.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn esc_peels_the_link_filter_before_the_attention_filter() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        app.project_mut().live.user_prs = vec![test_pr(7, "feature")];
        app.project_mut().filter.linked_to = Some("bork-1".into());
        app.project_mut().filter.needs_you = true;
        let ctx = app.action_context();
        assert!(footer_text(&app).contains("linked: bork-1"));

        app.clear_search(&ctx);

        assert_eq!(app.project().filter.linked_to, None);
        assert!(app.project().filter.needs_you);
        assert!(footer_text(&app).contains("needs you"));

        app.clear_search(&ctx);

        assert!(!app.project().filter.needs_you);
    }

    #[test]
    fn a_refresh_keeps_the_cursor_on_its_card_when_another_drops_out() {
        let mut app = test_app(vec![
            issue_linked_to_pr("bork-1", 7, None),
            issue_linked_to_pr("bork-2", 8, None),
            issue_linked_to_pr("bork-3", 9, None),
        ]);
        app.project_mut().live.user_prs = vec![
            test_pr(7, "first"),
            test_pr(8, "second"),
            test_pr(9, "third"),
        ];
        app.project_mut().filter.needs_you = true;
        app.project_mut().cursor.column = Column::CodeReview;
        app.project_mut().cursor.rows[Column::CodeReview.index()] = 1;
        assert_eq!(app.project().selected_issue().unwrap().id, "bork-2");

        app.project_mut().keep_selection(|project| {
            project.live.user_prs[0].checks = Some(ChecksStatus::Pending);
        });

        assert_eq!(app.project().selected_issue().unwrap().id, "bork-2");
    }

    #[test]
    fn a_refresh_that_leaves_nothing_needing_you_turns_the_filter_off() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        app.project_mut().live.user_prs = vec![test_pr(7, "feature")];
        app.project_mut().filter.needs_you = true;
        app.project_mut().cursor.column = Column::CodeReview;

        app.project_mut().keep_selection(|project| {
            project.live.user_prs[0].checks = Some(ChecksStatus::Pending);
        });

        assert!(!app.project().filter.needs_you);
        assert_eq!(app.project().selected_issue().unwrap().id, "bork-1");
    }

    #[test]
    fn done_cards_never_need_you() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        app.project_mut().live.user_prs = vec![test_pr(7, "feature")];
        assert_eq!(app.project().attention_count(), 1);

        app.project_mut().issues[0].column = Column::Done;
        assert_eq!(attention_of(&app), None);
        assert_eq!(app.project().attention_count(), 0);

        set_agent_status(&mut app, "bork-bork-1", AgentStatus::WaitingPermission);
        assert_eq!(attention_of(&app), None);
        assert_eq!(app.project().attention_count(), 0);
    }

    #[test]
    fn attention_count_sums_only_actionable_cards() {
        let mut app = test_app(vec![
            issue_linked_to_pr("bork-1", 7, None),
            issue_linked_to_pr("bork-2", 8, None),
        ]);
        let mut pending = test_pr(8, "other");
        pending.checks = Some(ChecksStatus::Pending);
        app.project_mut().live.user_prs = vec![test_pr(7, "feature"), pending];

        assert_eq!(app.project().attention_count(), 1);
    }

    #[test]
    fn hidden_project_counts_the_pr_of_an_unassigned_matching_worktree() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        let pr = test_pr(7, "bork-1/task");
        let live = &mut app.project_mut().live;
        live.background_branches = Some(HashMap::from([(
            "bork-1-task".to_string(),
            "bork-1/task".to_string(),
        )]));
        live.pr_statuses.insert("bork-1/task".into(), pr.clone());
        live.user_prs = vec![pr];

        let project = app.project();
        assert_eq!(project.branch_for(&project.issues[0]), Some("bork-1/task"));
        assert_eq!(
            crate::github_poll::Targets::for_project(project).branches,
            vec![("bork-1/task".to_string(), 1)]
        );
        assert_eq!(project.attention_count(), 1);
        assert_eq!(project.issues[0].worktree, None);
    }

    #[test]
    fn hidden_project_follows_a_branch_switched_while_hidden() {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.worktree = Some("bork-1-task".into());
        let mut app = test_app(vec![issue]);
        let pr = test_pr(7, "bork-1/new");
        let live = &mut app.project_mut().live;
        // Left over from the last full poll before the project was hidden.
        live.worktree_branches
            .insert("bork-1-task".into(), "bork-1/old".into());
        live.background_branches = Some(HashMap::from([(
            "bork-1-task".to_string(),
            "bork-1/new".to_string(),
        )]));
        live.pr_statuses.insert("bork-1/new".into(), pr.clone());
        live.user_prs = vec![pr];

        let project = app.project();
        assert_eq!(project.branch_for(&project.issues[0]), Some("bork-1/new"));
        assert_eq!(project.attention_count(), 1);
    }

    #[test]
    fn hidden_project_counts_drafts_on_an_unassigned_matching_worktree() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        let worktree = app.project().id().join("bork-1-task");
        let live = &mut app.project_mut().live;
        live.background_branches = Some(HashMap::from([(
            "bork-1-task".to_string(),
            "bork-1/task".to_string(),
        )]));
        live.tuicr_drafts.by_worktree.insert(worktree, 1);

        assert_eq!(app.project().attention_count(), 1);
        assert_eq!(app.project().issues[0].worktree, None);
    }

    #[test]
    fn background_branches_never_assign_or_clear_worktrees() {
        let mut assigned = test_issue("bork-1", Column::InProgress);
        assigned.worktree = Some("bork-1-clone".into());
        let mut app = test_app(vec![assigned, test_issue("bork-2", Column::InProgress)]);
        let live = &mut app.project_mut().live;
        // Left over from the last full poll before the project was hidden.
        live.worktree_branches
            .insert("bork-1-clone".into(), "bork-1/clone".into());
        live.background_branches = Some(HashMap::from([(
            "bork-2-task".to_string(),
            "bork-2/task".to_string(),
        )]));

        assert!(!app.project_mut().auto_assign_worktrees());
        assert!(!app.project_mut().clear_stale_worktrees());
        let issues = &app.project().issues;
        assert_eq!(issues[0].worktree.as_deref(), Some("bork-1-clone"));
        assert_eq!(issues[1].worktree, None);
    }

    fn comments_of(app: &App) -> u32 {
        app.project().unresolved_comments(&app.project().issues[0])
    }

    #[test]
    fn unresolved_comments_add_threads_and_tuicr_drafts() {
        let mut issue = issue_linked_to_pr("bork-1", 7, None);
        issue.worktree = Some("bork-1".into());
        let mut app = test_app(vec![issue]);
        let mut pr = test_pr(7, "feature");
        pr.unresolved_threads = 2;
        let worktree = app.project().id().join("bork-1");
        let live = &mut app.project_mut().live;
        live.pr_statuses_by_number.insert(7, pr.clone());
        live.tuicr_drafts.by_pr_url.insert(pr.url.clone(), 3);
        live.tuicr_drafts.by_worktree.insert(worktree, 1);

        assert_eq!(comments_of(&app), 6);
    }

    #[test]
    fn unresolved_comments_skip_closed_prs_and_done_cards() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        let mut pr = test_pr(7, "feature");
        pr.unresolved_threads = 2;
        pr.state = PrState::Merged;
        app.project_mut().live.pr_statuses_by_number.insert(7, pr);
        assert_eq!(comments_of(&app), 0);

        app.project_mut()
            .live
            .pr_statuses_by_number
            .get_mut(&7)
            .unwrap()
            .state = PrState::Open;
        assert_eq!(comments_of(&app), 2);
        app.project_mut().issues[0].column = Column::Done;
        assert_eq!(comments_of(&app), 0);
    }

    #[test]
    fn stack_cards_keep_their_count_when_the_stack_refresh_fails() {
        let mut issue = test_issue("bork-1", Column::CodeReview);
        issue.github_stack = Some(42);
        let mut app = test_app(vec![issue]);
        let member = |number| crate::types::GithubStackPullRequest {
            number,
            state: PrState::Open,
            is_draft: false,
            head_branch: format!("member-{number}"),
        };
        let live = &mut app.project_mut().live;
        live.stacks_available = true;
        live.github_stacks = vec![GithubStack {
            number: 42,
            url: String::new(),
            base_ref: "main".into(),
            open: true,
            pull_requests: vec![member(44), member(45)],
        }];
        for (number, threads) in [(44, 1), (45, 2)] {
            let mut pr = test_pr(number, &format!("member-{number}"));
            pr.unresolved_threads = threads;
            live.pr_statuses_by_number.insert(number, pr);
        }
        live.stack_errors.insert(42, "offline".into());

        assert_eq!(comments_of(&app), 3);
    }

    #[test]
    fn unresolved_comments_need_you_on_top_of_attention() {
        let mut app = test_app(vec![issue_linked_to_pr(
            "bork-1",
            7,
            Some(PrImportSource::ReviewRequested),
        )]);
        let mut pr = test_pr(7, "feature");
        pr.review = Some(crate::types::ReviewDecision::ReviewRequired);
        app.project_mut().live.review_requested_prs = vec![pr];
        assert_eq!(attention_of(&app), None);
        assert_eq!(app.project().attention_count(), 0);

        app.project_mut().live.review_requested_prs[0].unresolved_threads = 1;
        assert_eq!(attention_of(&app), None);
        assert_eq!(app.project().attention_count(), 1);
    }

    #[test]
    fn threads_where_you_spoke_last_wait_on_the_other_side() {
        let mut app = test_app(vec![issue_linked_to_pr(
            "bork-1",
            7,
            Some(PrImportSource::ReviewRequested),
        )]);
        let mut pr = test_pr(7, "feature");
        pr.unresolved_threads = 2;
        pr.unresolved_threads_by_you = 2;
        app.project_mut().live.review_requested_prs = vec![pr];

        // Your two review comments, no replies yet: shown, but not on you.
        assert_eq!(comments_of(&app), 2);
        assert_eq!(app.project().attention_count(), 0);

        // The author replied on one of them.
        app.project_mut().live.review_requested_prs[0].unresolved_threads_by_you = 1;
        assert_eq!(app.project().attention_count(), 1);
    }

    /// As the current hooks write it: every status names what it's on.
    fn set_agent_status(app: &mut App, session: &str, status: AgentStatus) {
        set_agent_status_info(app, session, status, Some("AskUserQuestion"));
    }

    fn set_agent_status_info(
        app: &mut App,
        session: &str,
        status: AgentStatus,
        activity: Option<&str>,
    ) {
        let live = &mut app.project_mut().live;
        live.active_sessions.insert(session.to_string());
        live.agent_statuses.insert(
            session.to_string(),
            AgentStatusInfo {
                status,
                activity: activity.map(str::to_string),
                updated_at: 0,
                ..Default::default()
            },
        );
    }

    #[test]
    fn a_waiting_status_from_the_old_hooks_reads_as_idle() {
        // Old hooks wrote these after you answered, or on the idle reminder,
        // and never named the prompt.
        for status in [AgentStatus::WaitingInput, AgentStatus::WaitingApproval] {
            let mut app = test_app(vec![test_issue("bork-1", Column::CodeReview)]);
            set_agent_status_info(&mut app, "bork-bork-1", status, None);
            let issue = app.project().issues[0].clone();

            assert_eq!(
                app.project().resolved_agent_status(&issue),
                AgentStatus::Idle,
                "{status}"
            );
            assert_eq!(app.project().attention_count(), 0, "{status}");
        }
    }

    #[test]
    fn a_permission_prompt_needs_you_without_an_activity() {
        // PermissionRequest has always written it, old hooks and new.
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        set_agent_status_info(
            &mut app,
            "bork-bork-1",
            AgentStatus::WaitingPermission,
            None,
        );

        assert_eq!(attention_of(&app), Some(Attention::AgentApproval));
    }

    #[test]
    fn an_agent_blocked_on_you_needs_you_and_passes_the_filter() {
        for (status, expected) in [
            (AgentStatus::WaitingPermission, Attention::AgentApproval),
            (AgentStatus::WaitingApproval, Attention::AgentApproval),
            (AgentStatus::WaitingInput, Attention::AgentQuestion),
        ] {
            let mut app = test_app(vec![
                test_issue("bork-1", Column::InProgress),
                test_issue("bork-2", Column::InProgress),
            ]);
            set_agent_status(&mut app, "bork-bork-1", status);
            set_agent_status(&mut app, "bork-bork-2", AgentStatus::Busy);
            app.project_mut().filter.needs_you = true;

            let visible = app.project().issues_in_column(Column::InProgress);

            assert_eq!(attention_of(&app), Some(expected), "{status}");
            assert_eq!(app.project().attention_count(), 1, "{status}");
            assert_eq!(visible.len(), 1, "{status}");
            assert_eq!(visible[0].1.id, "bork-1", "{status}");
        }
    }

    #[test]
    fn an_agent_that_errored_needs_you() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        set_agent_status(&mut app, "bork-bork-1", AgentStatus::Error);

        assert_eq!(attention_of(&app), Some(Attention::AgentError));
        assert_eq!(app.project().attention_count(), 1);
    }

    #[test]
    fn a_working_or_finished_agent_is_quiet() {
        for status in [AgentStatus::Busy, AgentStatus::Idle] {
            let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
            set_agent_status(&mut app, "bork-bork-1", status);

            assert_eq!(attention_of(&app), None, "{status}");
        }
    }

    #[test]
    fn a_blocked_status_left_by_a_dead_session_is_quiet() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        set_agent_status(&mut app, "bork-bork-1", AgentStatus::WaitingPermission);
        app.project_mut().live.active_sessions.clear();

        assert_eq!(attention_of(&app), None);
    }

    #[test]
    fn a_blocked_agent_outranks_its_pr() {
        let mut app = test_app(vec![issue_linked_to_pr("bork-1", 7, None)]);
        app.project_mut().live.user_prs = vec![test_pr(7, "feature")];
        set_agent_status(&mut app, "bork-bork-1", AgentStatus::WaitingPermission);

        assert_eq!(attention_of(&app), Some(Attention::AgentApproval));
    }

    /// An agent on bork-1 that finished its turn at `replied_at` seconds.
    fn app_with_reply(column: Column, replied_at: u64) -> App {
        let mut app = test_app(vec![test_issue("bork-1", column)]);
        let live = &mut app.project_mut().live;
        live.active_sessions.insert("bork-bork-1".to_string());
        live.agent_statuses.insert(
            "bork-bork-1".to_string(),
            AgentStatusInfo {
                status: AgentStatus::Idle,
                reply: Some("Should I open a PR?".to_string()),
                replied_at: Some(replied_at * 1000),
                updated_at: replied_at * 1000,
                ..Default::default()
            },
        );
        app
    }

    fn seen_at(app: &mut App, at: u64) -> bool {
        app.project_mut()
            .apply_sessions_seen(&HashMap::from([("bork-bork-1".to_string(), at)]))
    }

    /// The question of bork-1's unread reply ("" when it asks none), or
    /// `None` when nothing is unread.
    fn unread_reply(app: &App) -> Option<&str> {
        app.project()
            .unread_reply(&app.project().issues[0])
            .map(|reply| reply.question.unwrap_or(""))
    }

    #[test]
    fn an_unread_reply_carries_its_age_and_only_a_question_as_text() {
        let mut app = app_with_reply(Column::InProgress, 100);
        seen_at(&mut app, 90);
        fn reply(app: &App) -> UnreadReply<'_> {
            app.project()
                .unread_reply(&app.project().issues[0])
                .unwrap()
        }
        assert_eq!(reply(&app).age_secs, None, "no clock before the first poll");

        app.project_mut().live.polled_at = 100 + 12 * 60;
        assert_eq!(reply(&app).age_secs, Some(12 * 60));

        // A summary is unread too, but has no text worth showing.
        let info = app.project_mut().live.agent_statuses.get_mut("bork-bork-1");
        info.unwrap().reply = Some("Fixed the flaky test.".to_string());
        assert_eq!(reply(&app).question, None);
        assert_eq!(app.project().unread_count(), 1);
    }

    #[test]
    fn a_reply_is_unread_until_you_look_at_the_session() {
        let mut app = app_with_reply(Column::InProgress, 100);

        seen_at(&mut app, 90);
        assert_eq!(unread_reply(&app), Some("Should I open a PR?"));
        assert_eq!(app.project().unread_count(), 1);
        // Unread is not a reason the card needs you.
        assert_eq!(app.project().attention_count(), 0);

        assert!(seen_at(&mut app, 100), "reading it should redraw");
        assert_eq!(unread_reply(&app), None);
        assert_eq!(app.project().unread_count(), 0);
    }

    #[test]
    fn a_reply_read_while_attached_stays_read_after_you_leave() {
        let mut app = app_with_reply(Column::InProgress, 100);
        // Attached when the turn ended: the poll reports "now".
        seen_at(&mut app, 120);
        // Detached: tmux reports when you attached, before the reply.
        assert!(!seen_at(&mut app, 80));

        assert_eq!(unread_reply(&app), None);
    }

    #[test]
    fn a_reply_is_never_unread_when_the_last_look_is_unknown() {
        // Rex doesn't report when a session was last looked at.
        let mut app = app_with_reply(Column::InProgress, 100);
        app.project_mut().apply_sessions_seen(&HashMap::new());

        assert_eq!(unread_reply(&app), None);
    }

    #[test]
    fn done_cards_and_working_agents_have_no_unread_reply() {
        let mut done = app_with_reply(Column::Done, 100);
        seen_at(&mut done, 0);
        assert_eq!(unread_reply(&done), None);

        let mut busy = app_with_reply(Column::InProgress, 100);
        seen_at(&mut busy, 0);
        busy.project_mut()
            .live
            .agent_statuses
            .get_mut("bork-bork-1")
            .unwrap()
            .status = AgentStatus::Busy;
        assert_eq!(unread_reply(&busy), None);
    }

    #[test]
    fn a_closed_session_forgets_when_it_was_seen() {
        let mut app = app_with_reply(Column::InProgress, 100);
        seen_at(&mut app, 120);
        app.project_mut().apply_sessions_seen(&HashMap::new());

        assert!(app.project().live.session_seen.is_empty());
    }

    #[test]
    fn a_waiting_agent_shows_what_it_asks() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        set_agent_status_info(
            &mut app,
            "bork-bork-1",
            AgentStatus::WaitingPermission,
            Some("Bash"),
        );
        let info = app
            .project_mut()
            .live
            .agent_statuses
            .get_mut("bork-bork-1")
            .unwrap();
        info.prompt = Some("Bash: rm -rf build".to_string());
        assert_eq!(
            app.project().agent_prompt(&app.project().issues[0]),
            Some("Bash: rm -rf build")
        );

        // A prompt left in the file once the agent moved on is not shown.
        app.project_mut()
            .live
            .agent_statuses
            .get_mut("bork-bork-1")
            .unwrap()
            .status = AgentStatus::Busy;
        assert_eq!(app.project().agent_prompt(&app.project().issues[0]), None);
    }

    // ================================================================
    // detect_worktree (auto-detection logic)
    // ================================================================

    #[test]
    fn test_detect_worktree_exact_match() {
        let mut app = test_app(vec![test_issue("bork-8", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-8".into(), "bork-8/init-cli".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("bork-8".into())
        );
    }

    #[test]
    fn test_detect_worktree_prefix_match() {
        let mut app = test_app(vec![test_issue("bork-12", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-12-pr-status".into(), "bork-12/pr-status".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("bork-12-pr-status".into())
        );
    }

    #[test]
    fn test_detect_worktree_no_false_prefix() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-10".into(), "bork-10/something".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            None
        );
    }

    #[test]
    fn has_listening_ports_true_when_issue_session_has_ports() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        let session = app.project().issues[0].session_name(&app.project().config.project_name);
        app.project_mut()
            .live
            .listening_ports
            .insert(session, vec![3000]);
        assert!(app.project().has_listening_ports());
    }

    #[test]
    fn has_listening_ports_false_when_no_ports() {
        let app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        assert!(!app.project().has_listening_ports());
    }

    #[test]
    fn has_listening_ports_false_for_empty_port_list() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        let session = app.project().issues[0].session_name(&app.project().config.project_name);
        app.project_mut()
            .live
            .listening_ports
            .insert(session, vec![]);
        assert!(!app.project().has_listening_ports());
    }

    #[test]
    fn has_listening_ports_cache_invalidates_on_port_change() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        let session = app.project().issues[0].session_name(&app.project().config.project_name);
        // Prime the cache with a false result.
        assert!(!app.project().has_listening_ports());
        // A poll delta adds a port: the fingerprint changes, so the cache misses.
        app.project_mut()
            .live
            .listening_ports
            .insert(session.clone(), vec![3000]);
        assert!(app.project().has_listening_ports());
        // A poll delta clears the ports again: fingerprint changes back.
        app.project_mut()
            .live
            .listening_ports
            .insert(session, vec![]);
        assert!(!app.project().has_listening_ports());
    }

    #[test]
    fn linked_component_cache_invalidates_when_links_change() {
        let mut a = test_issue("bork-1", Column::Todo);
        let mut b = test_issue("bork-2", Column::Todo);
        let mut app = test_app(vec![a.clone(), b.clone()]);
        // No links yet: component is just the anchor.
        let component = app.project().linked_component("bork-1");
        assert_eq!(component.len(), 1);
        assert!(component.contains("bork-1"));
        // Link the two issues: the fingerprint changes, so the cache recomputes.
        a.linked_issues = vec!["bork-2".into()];
        b.linked_issues = vec!["bork-1".into()];
        app.project_mut().issues = vec![a, b];
        let component = app.project().linked_component("bork-1");
        assert_eq!(component.len(), 2);
        assert!(component.contains("bork-1"));
        assert!(component.contains("bork-2"));
    }

    #[test]
    fn linked_component_cache_distinguishes_anchors() {
        let mut a = test_issue("bork-1", Column::Todo);
        let mut b = test_issue("bork-2", Column::Todo);
        let c = test_issue("bork-3", Column::Todo);
        a.linked_issues = vec!["bork-2".into()];
        b.linked_issues = vec!["bork-1".into()];
        let app = test_app(vec![a, b, c]);
        // bork-1 and bork-2 form one component; bork-3 is isolated. Querying
        // different anchors back to back must not return a stale cached result.
        assert_eq!(app.project().linked_component("bork-1").len(), 2);
        assert_eq!(app.project().linked_component("bork-3").len(), 1);
        assert_eq!(app.project().linked_component("bork-1").len(), 2);
    }

    #[test]
    fn test_detect_worktree_no_match() {
        let mut app = test_app(vec![test_issue("bork-99", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-8".into(), "bork-8/init-cli".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            None
        );
    }

    #[test]
    fn test_detect_worktree_shortest_prefix_wins() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1-abc".into(), "bork-1/abc".into());
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1-a".into(), "bork-1/a".into());
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1-abcdef".into(), "bork-1/abcdef".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("bork-1-a".into())
        );
    }

    #[test]
    fn test_detect_worktree_exact_preferred_over_prefix() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".into(), "bork-1/feature".into());
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1-extended".into(), "bork-1/extended".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("bork-1".into())
        );
    }

    #[test]
    fn test_detect_worktree_case_insensitive() {
        let mut app = test_app(vec![test_issue("BORK-8", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-8".into(), "bork-8/feature".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("bork-8".into())
        );
    }

    #[test]
    fn test_detect_worktree_searches_frozen_keys() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Done)]);
        app.project_mut()
            .live
            .frozen_worktree_branches
            .insert("bork-1".into(), "bork-1/feature".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("bork-1".into())
        );
    }

    #[test]
    fn test_detect_worktree_project_prefixed_dir() {
        let mut app = test_app(vec![test_issue("doc-1929", Column::InProgress)]);
        app.project_mut().live.worktree_branches.insert(
            "legora-doc-1929-show-hidden-data".into(),
            "doc-1929/show-hidden-data".into(),
        );
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("legora-doc-1929-show-hidden-data".into())
        );
    }

    #[test]
    fn test_detect_worktree_project_prefixed_no_slug() {
        let mut app = test_app(vec![test_issue("doc-1929", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("legora-doc-1929".into(), "doc-1929/feature".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("legora-doc-1929".into())
        );
    }

    #[test]
    fn test_detect_worktree_no_false_substring_match() {
        let mut app = test_app(vec![test_issue("doc-1", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("legora-doc-12-something".into(), "doc-12/something".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            None
        );
    }

    #[test]
    fn test_detect_worktree_exact_preferred_over_substring() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".into(), "bork-1/feature".into());
        app.project_mut()
            .live
            .worktree_branches
            .insert("legora-bork-1-extended".into(), "bork-1/extended".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("bork-1".into())
        );
    }

    #[test]
    fn test_detect_worktree_id_with_slug_suffix() {
        let mut app = test_app(vec![test_issue("bork-14", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-14-fix-auth".into(), "bork-14/fix-auth".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("bork-14-fix-auth".into())
        );
    }

    #[test]
    fn test_detect_worktree_linear_id_with_slug_suffix() {
        let mut app = test_app(vec![test_issue("vil-123", Column::InProgress)]);
        app.project_mut().live.worktree_branches.insert(
            "vil-123-fix-auth-flow".into(),
            "vil-123/fix-auth-flow".into(),
        );
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            Some("vil-123-fix-auth-flow".into())
        );
    }

    #[test]
    fn test_detect_worktree_slug_suffix_no_false_positive() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-14-fix-auth".into(), "bork-14/fix-auth".into());
        assert_eq!(
            app.project()
                .detect_worktree(&app.project().issues[0].clone()),
            None
        );
    }

    // ================================================================
    // auto_assign_worktrees / clear_stale_worktrees
    // ================================================================

    #[test]
    fn test_auto_assign_sets_worktree_on_none() {
        let mut app = test_app(vec![test_issue("bork-8", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-8".into(), "bork-8/init-cli".into());
        assert!(app.project().issues[0].worktree.is_none());
        let changed = app.project_mut().auto_assign_worktrees();
        assert!(changed);
        assert_eq!(app.project().issues[0].worktree, Some("bork-8".into()));
    }

    #[test]
    fn test_auto_assign_skips_already_assigned() {
        let mut issue = test_issue("bork-8", Column::InProgress);
        issue.worktree = Some("bork-8".into());
        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-8".into(), "bork-8/init-cli".into());
        let changed = app.project_mut().auto_assign_worktrees();
        assert!(!changed);
    }

    #[test]
    fn test_auto_assign_skips_orchestrator_issues() {
        let mut issue = test_issue("bork-8", Column::InProgress);
        issue.kind = IssueKind::Orchestrator;
        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-8".into(), "bork-8/init-cli".into());
        let changed = app.project_mut().auto_assign_worktrees();
        assert!(!changed);
        assert!(app.project().issues[0].worktree.is_none());
    }

    #[test]
    fn test_auto_assign_returns_false_when_no_match() {
        let mut app = test_app(vec![test_issue("bork-99", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-8".into(), "bork-8/init-cli".into());
        let changed = app.project_mut().auto_assign_worktrees();
        assert!(!changed);
        assert!(app.project().issues[0].worktree.is_none());
    }

    #[test]
    fn a_pruned_worktree_is_not_reassigned_from_the_stale_poll_cache() {
        use crate::prune::{PruneOutcome, PruneResult, RemoveOutcome};

        let mut issue = test_issue("bork-8", Column::InProgress);
        issue.worktree = Some("bork-8-init-cli".into());
        let mut app = test_app(vec![issue]);
        let project = app.project_mut();
        project
            .live
            .worktree_branches
            .insert("bork-8-init-cli".into(), "bork-8/init-cli".into());
        project.move_issue_to_column(0, Column::Done);

        let outcome = PruneOutcome {
            results: vec![PruneResult {
                worktree: "bork-8-init-cli".into(),
                outcome: RemoveOutcome::Removed,
            }],
        };
        project.apply_prune_outcome(&outcome, 1_700_000_000);
        project.auto_assign_worktrees();

        let issue = &app.project().issues[0];
        assert_eq!(issue.worktree, None);
        assert_eq!(issue.pruned_at, Some(1_700_000_000));
        assert_eq!(app.project().last_prune_at, Some(1_700_000_000));
    }

    #[test]
    fn test_auto_assign_clears_pruned_at() {
        let mut issue = test_issue("bork-8", Column::InProgress);
        issue.pruned_at = Some(1_700_000_000);
        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-8".into(), "bork-8/init-cli".into());
        let changed = app.project_mut().auto_assign_worktrees();
        assert!(changed);
        assert_eq!(app.project().issues[0].worktree, Some("bork-8".into()));
        assert!(
            app.project().issues[0].pruned_at.is_none(),
            "pruned_at should clear when a new worktree gets attached"
        );
    }

    #[test]
    fn test_clear_stale_removes_missing_worktree() {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.worktree = Some("bork-1-deleted".into());
        let mut app = test_app(vec![issue]);
        // No entries in worktree_branches or frozen for "bork-1-deleted"
        let changed = app.project_mut().clear_stale_worktrees();
        assert!(changed);
        assert!(app.project().issues[0].worktree.is_none());
    }

    #[test]
    fn test_clear_stale_keeps_valid_worktree() {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.worktree = Some("bork-1".into());
        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".into(), "bork-1/feature".into());
        let changed = app.project_mut().clear_stale_worktrees();
        assert!(!changed);
        assert_eq!(app.project().issues[0].worktree, Some("bork-1".into()));
    }

    #[test]
    fn test_clear_stale_keeps_frozen_worktree() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.worktree = Some("bork-1".into());
        let mut app = test_app(vec![issue]);
        // Not in worktree_branches, but in frozen
        app.project_mut()
            .live
            .frozen_worktree_branches
            .insert("bork-1".into(), "bork-1/feature".into());
        let changed = app.project_mut().clear_stale_worktrees();
        assert!(!changed);
        assert_eq!(app.project().issues[0].worktree, Some("bork-1".into()));
    }

    #[test]
    fn test_auto_assign_freezes_done_issues() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Done)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".into(), "bork-1/feature".into());
        app.project_mut().live.worktree_statuses.insert(
            "bork-1".into(),
            WorktreeStatus {
                staged: 3,
                unstaged: 1,
            },
        );
        let changed = app.project_mut().auto_assign_worktrees();
        assert!(changed);
        assert_eq!(app.project().issues[0].worktree, Some("bork-1".into()));
        // Should have frozen the worktree data
        assert!(app
            .project()
            .live
            .frozen_worktree_branches
            .contains_key("bork-1"));
        assert_eq!(
            app.project_mut()
                .live
                .frozen_worktree_branches
                .get("bork-1"),
            Some(&"bork-1/feature".into())
        );
        assert!(app
            .project()
            .live
            .frozen_worktree_statuses
            .contains_key("bork-1"));
        assert_eq!(
            app.project().live.frozen_worktree_statuses["bork-1"].staged,
            3
        );
    }

    #[test]
    fn test_auto_assign_does_not_freeze_non_done_issues() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".into(), "bork-1/feature".into());
        app.project_mut().auto_assign_worktrees();
        assert!(app.project().live.frozen_worktree_branches.is_empty());
        assert!(app.project().live.frozen_worktree_statuses.is_empty());
    }

    #[test]
    fn test_auto_assign_uses_frozen_keys_for_done_issues() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Done)]);
        // Not in worktree_branches (git worker skips Done), but in frozen
        app.project_mut()
            .live
            .frozen_worktree_branches
            .insert("bork-1".into(), "bork-1/feature".into());
        let changed = app.project_mut().auto_assign_worktrees();
        assert!(changed);
        assert_eq!(app.project().issues[0].worktree, Some("bork-1".into()));
    }

    #[test]
    fn test_auto_assign_multiple_issues() {
        let mut app = test_app(vec![
            test_issue("bork-1", Column::InProgress),
            test_issue("bork-2", Column::InProgress),
            test_issue("bork-99", Column::InProgress),
        ]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".into(), "bork-1/feat".into());
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-2".into(), "bork-2/feat".into());
        let changed = app.project_mut().auto_assign_worktrees();
        assert!(changed);
        assert_eq!(app.project().issues[0].worktree, Some("bork-1".into()));
        assert_eq!(app.project().issues[1].worktree, Some("bork-2".into()));
        assert_eq!(app.project().issues[2].worktree, None); // no match for bork-99
    }

    #[test]
    fn test_clear_stale_does_not_touch_none() {
        let app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        // worktree is already None, should not count as changed
        assert!(app.project().issues[0].worktree.is_none());
    }

    // ================================================================
    // branch_for / pr_for (use persisted worktree field)
    // ================================================================

    #[test]
    fn test_branch_for_with_persisted_worktree() {
        let mut issue = test_issue("bork-8", Column::InProgress);
        issue.worktree = Some("bork-8".into());
        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-8".into(), "bork-8/init-cli".into());
        assert_eq!(
            app.project().branch_for(&app.project().issues[0].clone()),
            Some("bork-8/init-cli")
        );
    }

    #[test]
    fn test_branch_for_no_worktree_assigned() {
        let app = test_app(vec![test_issue("bork-99", Column::InProgress)]);
        assert_eq!(app.project().branch_for(&app.project().issues[0]), None);
    }

    #[test]
    fn test_pr_for_with_persisted_worktree() {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.worktree = Some("bork-1".into());
        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".into(), "bork-1/my-feature".into());
        app.project_mut()
            .live
            .pr_statuses
            .insert("bork-1/my-feature".into(), test_pr(42, "bork-1/my-feature"));
        let pr = app
            .project()
            .pr_for(&app.project().issues[0].clone())
            .unwrap();
        assert_eq!(pr.number, 42);
    }

    #[test]
    fn test_pr_for_no_worktree_returns_none() {
        let app = test_app(vec![test_issue("bork-99", Column::InProgress)]);
        assert!(app.project().pr_for(&app.project().issues[0]).is_none());
    }

    #[test]
    fn test_pr_for_different_issues_get_correct_prs() {
        let mut issue1 = test_issue("bork-1", Column::InProgress);
        issue1.worktree = Some("bork-1".into());
        let mut issue2 = test_issue("bork-2", Column::InProgress);
        issue2.worktree = Some("bork-2".into());
        let mut app = test_app(vec![issue1, issue2]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".into(), "branch-a".into());
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-2".into(), "branch-b".into());
        app.project_mut()
            .live
            .pr_statuses
            .insert("branch-a".into(), test_pr(10, "branch-a"));
        app.project_mut()
            .live
            .pr_statuses
            .insert("branch-b".into(), test_pr(20, "branch-b"));
        let issues = app.project_mut().issues.clone();
        assert_eq!(app.project().pr_for(&issues[0]).unwrap().number, 10);
        assert_eq!(app.project().pr_for(&issues[1]).unwrap().number, 20);
    }

    // ================================================================
    // sync_prs_as_issues (auto-import PRs)
    // ================================================================

    fn stack_import_fixture(source: PrImportSource) -> App {
        let mut owner = test_issue("bork-1", Column::InProgress);
        owner.github_stack = Some(42);
        let mut app = test_app(vec![owner]);
        app.project_mut().config.auto_import_authored_prs = true;
        app.project_mut().config.auto_import_reviews = true;
        let pr = test_pr(44, "new-member");
        let live = &mut app.project_mut().live;
        live.pr_poll_done = true;
        match source {
            PrImportSource::Authored => live.user_prs.push(pr),
            PrImportSource::ReviewRequested => live.review_requested_prs.push(pr),
        }
        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 2);
        app.project_mut().live.github_stacks = vec![GithubStack {
            number: 42,
            url: String::new(),
            base_ref: "main".into(),
            open: true,
            pull_requests: vec![crate::types::GithubStackPullRequest {
                number: 44,
                state: PrState::Open,
                is_draft: false,
                head_branch: "new-member".into(),
            }],
        }];
        app
    }

    #[test]
    fn fresh_stack_membership_reconciles_untouched_imports_without_reimporting() {
        for source in [PrImportSource::Authored, PrImportSource::ReviewRequested] {
            let mut app = stack_import_fixture(source);
            let empty = HashSet::new();
            assert_eq!(
                app.project_mut()
                    .reconcile_stack_imports(&HashSet::new(), &empty),
                0
            );
            app.project_mut()
                .live
                .stack_errors
                .insert(42, "offline".into());
            assert_eq!(
                app.project_mut()
                    .reconcile_stack_imports(&HashSet::from([42]), &empty),
                0
            );
            app.project_mut().live.stack_errors.clear();
            assert_eq!(
                app.project_mut()
                    .reconcile_stack_imports(&HashSet::from([42]), &empty),
                1
            );
            app.project_mut().sync_prs_as_issues();
            assert_eq!(app.project().issues.len(), 1);
            assert_eq!(app.project().issues[0].id, "bork-1");
            assert_eq!(
                app.project_mut()
                    .reconcile_stack_imports(&HashSet::from([42]), &empty),
                0
            );
        }
    }

    #[test]
    fn stack_reconciliation_preserves_edited_manual_and_legacy_cards() {
        let edits: Vec<fn(&mut Issue)> = vec![
            |i| i.title.push_str(" my notes"),
            |i| i.prompt = Some("custom notes".into()),
            |i| i.column = Column::Done,
            // The imported mode depends on which agents are installed.
            |i| i.agent_mode = i.agent_mode.toggle(),
            |i| i.kind = IssueKind::NonAgentic,
            |i| i.worktree = Some("worktree".into()),
            |i| {
                i.sessions.insert(AgentKind::Codex, "session".into());
            },
            |i| i.setup_ran = true,
            |i| i.pruned_at = Some(100),
            |i| i.linked_issues.push("bork-1".into()),
            |i| {
                i.linear_links.push(crate::types::LinkedLinear {
                    id: "id".into(),
                    identifier: "ENG-1".into(),
                    url: "url".into(),
                    imported: false,
                })
            },
            |i| {
                i.github_pr_links.push(LinkedGithubPr {
                    number: 45,
                    imported: false,
                    import_source: None,
                })
            },
            |i| i.github_pr_links[0].imported = false,
            |i| i.pr_import_baseline = None,
            |i| i.github_stack = Some(99),
        ];
        for edit in edits {
            let mut app = stack_import_fixture(PrImportSource::ReviewRequested);
            edit(&mut app.project_mut().issues[1]);
            let before = app.project().issues.clone();
            assert_eq!(
                app.project_mut()
                    .reconcile_stack_imports(&HashSet::from([42]), &HashSet::new()),
                0
            );
            assert_eq!(app.project().issues, before);
        }
    }

    #[test]
    fn stack_reconciliation_preserves_running_referenced_and_protected_cards() {
        for protection in 0..5 {
            let mut app = stack_import_fixture(PrImportSource::ReviewRequested);
            let issue = app.project().issues[1].clone();
            let mut protected = HashSet::new();
            match protection {
                0 => {
                    protected.insert(issue.id.clone());
                }
                1 => {
                    let session = issue.session_name(&app.project().config.project_name);
                    app.project_mut().live.active_sessions.insert(session);
                }
                2 => app.project_mut().issues[0]
                    .linked_issues
                    .push(issue.id.to_uppercase()),
                3 => {
                    app.project_mut()
                        .live
                        .worktree_branches
                        .insert(format!("{}-work", issue.id), "branch".into());
                }
                _ => {
                    app.project_mut()
                        .marked_issues
                        .insert(issue.id.to_lowercase());
                }
            }
            assert_eq!(
                app.project_mut()
                    .reconcile_stack_imports(&HashSet::from([42]), &protected),
                0
            );
            assert_eq!(app.project().issues.len(), 2);
        }
    }

    #[test]
    fn import_baseline_survives_restart_and_external_state_merge() {
        let mut app = stack_import_fixture(PrImportSource::ReviewRequested);
        let original = app.project().issues[1].clone();
        let encoded = serde_json::to_string(&original).unwrap();
        let loaded: Issue = serde_json::from_str(&encoded).unwrap();
        assert!(loaded.is_untouched_pr_import());
        app.project_mut().issues[1] = loaded;
        app.project_mut().config.review_prompt = Some("new default".into());
        assert_eq!(
            app.project_mut()
                .reconcile_stack_imports(&HashSet::from([42]), &HashSet::new()),
            1
        );
        let mut base = original.clone();
        base.pr_import_baseline = None;
        let mut memory = base.clone();
        merge_issue_fields(&mut memory, &base, &original);
        assert_eq!(memory.pr_import_baseline, original.pr_import_baseline);
    }

    #[test]
    fn plan_mode_import_saved_before_baselines_had_a_mode_is_still_untouched() {
        let app = stack_import_fixture(PrImportSource::ReviewRequested);
        let mut original = app.project().issues[1].clone();
        original.agent_mode = crate::types::AgentMode::Plan;
        let mut encoded = serde_json::to_value(&original).unwrap();
        encoded["pr_import_baseline"]
            .as_object_mut()
            .unwrap()
            .remove("agent_mode");

        let loaded: Issue = serde_json::from_value(encoded).unwrap();

        assert!(loaded.is_untouched_pr_import());
    }

    #[test]
    fn import_with_a_changed_mode_is_not_untouched() {
        let app = stack_import_fixture(PrImportSource::ReviewRequested);
        let mut issue = app.project().issues[1].clone();
        assert!(issue.is_untouched_pr_import());

        issue.agent_mode = issue.agent_mode.toggle();

        assert!(!issue.is_untouched_pr_import());
    }

    /// A board whose only card was auto-imported from PR 7.
    fn board_with_auto_imported_pr() -> App {
        let mut app = test_app(vec![]);
        let live = &mut app.project_mut().live;
        live.user_prs = vec![test_pr(7, "feature/login")];
        live.pr_poll_done = true;
        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues[0].title, "PR #7");
        app.project_mut().mark_saved();
        app
    }

    /// A board whose only card links PR 7 (titled "PR #7"), imported from
    /// the picker or attached by hand.
    fn board_with_linked_pr(imported: bool) -> App {
        let source = imported.then_some(PrImportSource::Authored);
        let mut issue = issue_linked_to_pr("bork-1", 7, source);
        issue.title = "PR #7".into();
        let mut app = test_app(vec![issue]);
        let live = &mut app.project_mut().live;
        live.pr_statuses_by_number
            .insert(7, test_pr(7, "feature/login"));
        app
    }

    /// A PR poll that finds PR 7 renamed to `title`. Returns whether a card
    /// was retitled.
    fn poll_finds_pr_renamed(app: &mut App, title: &str, protected: &[&str]) -> bool {
        let project = app.project_mut();
        let previous = project.imported_pr_titles();
        let live = &mut project.live;
        let known = live
            .user_prs
            .iter_mut()
            .chain(live.pr_statuses_by_number.values_mut());
        for pr in known.filter(|pr| pr.number == 7) {
            pr.title = title.into();
        }
        let protected = protected.iter().map(|id| id.to_string()).collect();
        project.refresh_imported_pr_titles(&previous, &protected)
    }

    #[test]
    fn imported_card_takes_the_new_title_of_its_pr() {
        let mut app = board_with_auto_imported_pr();

        assert!(poll_finds_pr_renamed(
            &mut app,
            "Fix the login redirect",
            &[]
        ));

        let project = app.project();
        assert_eq!(project.issues[0].title, "Fix the login redirect");
        assert!(project.is_dirty());
        // Still the card bork imported, so a stack can absorb it later.
        assert!(project.issues[0].is_untouched_pr_import());
    }

    #[test]
    fn imported_card_with_an_unchanged_pr_title_is_left_alone() {
        let mut app = board_with_auto_imported_pr();

        assert!(!poll_finds_pr_renamed(&mut app, "PR #7", &[]));
        assert!(!app.project().is_dirty());
    }

    #[test]
    fn imported_cards_with_a_hand_edited_title_keep_it() {
        for mut app in [board_with_auto_imported_pr(), board_with_linked_pr(true)] {
            app.project_mut().issues[0].title = "Login bug (mine)".into();

            assert!(!poll_finds_pr_renamed(
                &mut app,
                "Fix the login redirect",
                &[]
            ));
            // A later poll with no rename must not undo the edit either.
            assert!(!poll_finds_pr_renamed(
                &mut app,
                "Fix the login redirect",
                &[]
            ));

            assert_eq!(app.project().issues[0].title, "Login bug (mine)");
            assert!(!app.project().is_dirty());
        }
    }

    #[test]
    fn card_imported_from_the_picker_follows_its_pr() {
        let mut app = board_with_linked_pr(true);

        assert!(poll_finds_pr_renamed(
            &mut app,
            "Fix the login redirect",
            &[]
        ));

        assert_eq!(app.project().issues[0].title, "Fix the login redirect");
    }

    #[test]
    fn card_open_in_the_edit_dialog_is_not_retitled_under_it() {
        let mut app = board_with_auto_imported_pr();
        let id = app.project().issues[0].id.clone();

        assert!(!poll_finds_pr_renamed(
            &mut app,
            "Fix the login redirect",
            &[&id]
        ));
        assert_eq!(app.project().issues[0].title, "PR #7");

        // The dialog saved the title unchanged, so the next poll catches up.
        assert!(poll_finds_pr_renamed(
            &mut app,
            "Fix the login redirect",
            &[]
        ));
    }

    #[test]
    fn card_the_user_created_keeps_its_title_when_a_pr_is_attached() {
        let mut app = board_with_linked_pr(false);

        assert!(!poll_finds_pr_renamed(
            &mut app,
            "Fix the login redirect",
            &[]
        ));

        assert_eq!(app.project().issues[0].title, "PR #7");
    }

    #[test]
    fn card_with_several_prs_follows_the_one_it_was_imported_from() {
        let mut app = board_with_linked_pr(true);
        let project = app.project_mut();
        project.issues[0].github_pr_links.insert(
            0,
            LinkedGithubPr {
                number: 8,
                imported: false,
                import_source: None,
            },
        );
        let mut attached = test_pr(8, "feature/follow-up");
        attached.title = "Follow-up".into();
        project.live.pr_statuses_by_number.insert(8, attached);

        assert!(poll_finds_pr_renamed(
            &mut app,
            "Fix the login redirect",
            &[]
        ));

        assert_eq!(app.project().issues[0].title, "Fix the login redirect");
    }

    #[test]
    fn sync_prs_imports_open_pr_as_issue() {
        let mut app = test_app(vec![]);
        app.project_mut().live.user_prs = vec![test_pr(1, "feature/new")];
        app.project_mut().live.pr_poll_done = true;

        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
        assert_eq!(app.project().issues[0].title, "PR #1");
        assert_eq!(app.project().issues[0].column, Column::CodeReview);
        assert!(app.project().issues[0].has_pr_number(1));
    }

    #[test]
    fn sync_prs_skips_authored_when_disabled() {
        let mut app = test_app(vec![]);
        app.project_mut().config.auto_import_authored_prs = false;
        app.project_mut().live.user_prs = vec![test_pr(1, "feature/new")];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert!(app.project().issues.is_empty());
    }

    #[test]
    fn sync_prs_skips_reviews_when_disabled() {
        let mut app = test_app(vec![]);
        app.project_mut().config.auto_import_reviews = false;
        app.project_mut().live.review_requested_prs = vec![test_pr(7, "someones/branch")];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert!(app.project().issues.is_empty());
    }

    #[test]
    fn incomplete_discovery_preserves_existing_imported_issues() {
        let mut app = test_app(vec![]);
        app.project_mut().live.pr_poll_done = true;
        app.project_mut().live.user_prs = vec![test_pr(1, "my-feature")];
        app.project_mut().live.review_requested_prs = vec![test_pr(2, "their-feature")];
        app.project_mut().sync_prs_as_issues();
        assert_eq!(app.project().issues.len(), 2);
        let before = app.project().issues.clone();
        app.project_mut().live.user_prs.clear();
        app.project_mut().live.review_requested_prs.clear();
        app.project_mut().live.authored_prs_ready = Some(false);
        app.project_mut().live.review_prs_ready = Some(false);
        app.project_mut().sync_prs_as_issues();
        assert_eq!(app.project().issues, before);
    }

    /// An app with one authored PR card whose session is alive, and the PR
    /// already gone from the live set. Returns the card's session name.
    fn app_with_closed_pr_and_live_session() -> (App, String) {
        let mut app = test_app(vec![]);
        app.project_mut().live.pr_poll_done = true;
        app.project_mut().live.user_prs = vec![test_pr(1, "my-feature")];
        app.project_mut().sync_prs_as_issues();
        let session = app.project().issues[0].session_name(&app.project().config.project_name);
        app.project_mut()
            .live
            .active_sessions
            .insert(session.clone());
        app.project_mut().live.user_prs.clear();
        (app, session)
    }

    #[test]
    fn merged_authored_pr_with_live_session_moves_to_done_instead_of_vanishing() {
        let (mut app, _) = app_with_closed_pr_and_live_session();

        let (changed, message) = app.project_mut().sync_prs_as_issues();

        assert!(changed);
        assert_eq!(app.project().issues.len(), 1);
        assert_eq!(app.project().issues[0].column, Column::Done);
        assert!(app.project().issues[0].parked_after_pr_close);
        assert_eq!(
            message.as_deref(),
            Some("Moved 1 closed PR to Done, session still running")
        );
    }

    #[test]
    fn parked_card_session_outlives_the_done_ttl() {
        let (mut app, _) = app_with_closed_pr_and_live_session();
        app.project_mut().sync_prs_as_issues();
        let done_at = app.project().issues[0].done_at.unwrap();
        let ttl = app.project().config.done_session_ttl;

        let cleanup = app
            .project()
            .issues_needing_session_cleanup(done_at + ttl * 10);

        assert!(cleanup.is_empty());
    }

    #[test]
    fn parked_card_is_left_alone_by_later_syncs() {
        let (mut app, _) = app_with_closed_pr_and_live_session();
        app.project_mut().sync_prs_as_issues();

        assert_eq!(app.project_mut().sync_prs_as_issues(), (false, None));
        assert_eq!(app.project().issues[0].column, Column::Done);
    }

    #[test]
    fn parked_card_moved_back_to_in_progress_stays_there() {
        let (mut app, _) = app_with_closed_pr_and_live_session();
        app.project_mut().sync_prs_as_issues();
        app.project_mut().issues[0].move_to_column(Column::InProgress, unix_now());

        assert_eq!(app.project_mut().sync_prs_as_issues(), (false, None));
        assert_eq!(app.project().issues[0].column, Column::InProgress);
    }

    #[test]
    fn parked_card_is_removed_once_its_session_ends() {
        let (mut app, session) = app_with_closed_pr_and_live_session();
        app.project_mut().sync_prs_as_issues();
        app.project_mut().live.active_sessions.remove(&session);

        let (changed, _) = app.project_mut().sync_prs_as_issues();

        assert!(changed);
        assert!(app.project().issues.is_empty());
    }

    #[test]
    fn merged_authored_pr_without_a_session_is_removed() {
        let mut app = test_app(vec![]);
        app.project_mut().live.pr_poll_done = true;
        app.project_mut().live.user_prs = vec![test_pr(1, "my-feature")];
        app.project_mut().sync_prs_as_issues();
        app.project_mut().live.user_prs.clear();

        app.project_mut().sync_prs_as_issues();

        assert!(app.project().issues.is_empty());
    }

    #[test]
    fn review_discovery_imports_others_before_authored_query_finishes() {
        let mut app = test_app(vec![]);
        let mut own = test_pr(1, "own-feature");
        own.author = "me".into();
        let mut other = test_pr(2, "other-feature");
        other.author = "other".into();
        app.project_mut().live.github_user = Some("me".into());
        app.project_mut().live.review_requested_prs = vec![own, other];
        app.project_mut().live.pr_poll_done = true;
        app.project_mut().live.review_prs_ready = Some(true);
        app.project_mut().live.authored_prs_ready = Some(false);
        app.project_mut().sync_prs_as_issues();
        assert_eq!(app.project().issues.len(), 1);
        assert!(app.project().issues[0].has_pr_number(2));
        assert_eq!(app.project().issues[0].column, Column::CodeReview);
    }

    #[test]
    fn github_picker_can_open_before_any_prs_are_loaded() {
        let mut app = test_app(vec![]);
        app.project_mut().github_available = true;
        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        assert_eq!(app.input_mode(), InputMode::LinearPicker);
        assert_eq!(app.picker_tab, ImportSource::GitHub);
    }

    #[test]
    fn sync_prs_imports_reviews_when_enabled() {
        let mut app = test_app(vec![]);
        app.project_mut().live.review_requested_prs = vec![test_pr(7, "someones/branch")];
        app.project_mut().live.pr_poll_done = true;

        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
        assert_eq!(
            app.project().issues[0].primary_pr_import_source(),
            Some(PrImportSource::ReviewRequested)
        );
    }

    #[test]
    fn sync_prs_reconciles_stale_review_tag_on_own_pr() {
        let mut existing = test_issue("bork-1", Column::CodeReview);
        existing.github_pr_links = vec![LinkedGithubPr {
            number: 7,
            imported: true,
            import_source: Some(PrImportSource::ReviewRequested),
        }];
        let mut app = test_app(vec![existing]);
        app.project_mut().live.github_user = Some("testuser".into());
        app.project_mut()
            .live
            .pr_statuses_by_number
            .insert(7, test_pr(7, "feature"));
        app.project_mut().live.pr_poll_done = true;

        let (changed, _) = app.project_mut().sync_prs_as_issues();

        assert!(changed, "a retag must be persisted");
        assert_eq!(
            app.project().issues[0].primary_pr_import_source(),
            Some(PrImportSource::Authored)
        );
    }

    #[test]
    fn sync_prs_imports_fork_review_pr() {
        let mut app = test_app(vec![]);
        let mut pr = test_pr(106, "linear-api-fallback");
        pr.is_cross_repository = true;
        app.project_mut().live.review_requested_prs = vec![pr];
        app.project_mut().live.pr_poll_done = true;

        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
        assert!(app.project().issues[0].has_pr_number(106));
        assert_eq!(
            app.project().issues[0].primary_pr_import_source(),
            Some(PrImportSource::ReviewRequested)
        );
    }

    #[test]
    fn sync_prs_fork_pr_skips_branch_checks() {
        // Fork branches named like an issue id (or "main") live in another
        // repo's namespace, so branch-based dedup must not apply.
        let existing = test_issue("bork-1", Column::InProgress);
        let mut app = test_app(vec![existing]);
        let mut prefix_pr = test_pr(50, "bork-1/some-fork-branch");
        prefix_pr.is_cross_repository = true;
        let mut main_pr = test_pr(51, "main");
        main_pr.is_cross_repository = true;
        app.project_mut().live.review_requested_prs = vec![prefix_pr, main_pr];
        app.project_mut().live.pr_poll_done = true;

        assert!(app.project_mut().sync_prs_as_issues().0);
        let issues = &app.project().issues;
        assert!(issues.iter().any(|i| i.has_pr_number(50)));
        assert!(issues.iter().any(|i| i.has_pr_number(51)));
    }

    #[test]
    fn sync_prs_fork_pr_dedups_by_number() {
        let mut existing = test_issue("bork-1", Column::CodeReview);
        existing.github_pr_links = vec![LinkedGithubPr {
            number: 106,
            imported: true,
            import_source: Some(PrImportSource::ReviewRequested),
        }];
        let mut app = test_app(vec![existing]);
        let mut pr = test_pr(106, "linear-api-fallback");
        pr.is_cross_repository = true;
        app.project_mut().live.review_requested_prs = vec![pr];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
    }

    #[test]
    fn sync_prs_disabled_reviews_still_complete_existing() {
        // Throwaway-repo case: auto-import off, but a previously imported
        // review issue should still move to Done once the review clears.
        let mut existing = test_issue("bork-1", Column::CodeReview);
        existing.github_pr_links = vec![LinkedGithubPr {
            number: 7,
            imported: true,
            import_source: Some(PrImportSource::ReviewRequested),
        }];
        let mut app = test_app(vec![existing]);
        app.project_mut().config.auto_import_reviews = false;
        // PR #7 no longer in the live review set.
        app.project_mut().live.review_requested_prs = vec![];
        app.project_mut().live.pr_poll_done = true;

        let (changed, _) = app.project_mut().sync_prs_as_issues();
        assert!(changed);
        assert_eq!(app.project().issues[0].column, Column::Done);
    }

    #[test]
    fn sync_prs_keeps_review_open_while_changes_requested() {
        let mut existing = test_issue("bork-1", Column::CodeReview);
        existing.github_pr_links = vec![LinkedGithubPr {
            number: 7,
            imported: true,
            import_source: Some(PrImportSource::ReviewRequested),
        }];
        let mut app = test_app(vec![existing]);
        app.project_mut().live.review_requested_prs = vec![];
        app.project_mut().live.changes_requested_prs = vec![7];
        app.project_mut().live.pr_poll_done = true;

        app.project_mut().sync_prs_as_issues();
        assert_eq!(app.project().issues[0].column, Column::CodeReview);
    }

    #[test]
    fn sync_prs_skips_when_no_user_prs() {
        let mut app = test_app(vec![]);
        // user_prs is empty by default
        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert!(app.project().issues.is_empty());
    }

    #[test]
    fn sync_prs_skips_draft_prs() {
        let mut app = test_app(vec![]);
        let mut pr = test_pr(1, "feature/new");
        pr.is_draft = true;
        app.project_mut().live.user_prs = vec![pr];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert!(app.project().issues.is_empty());
    }

    #[test]
    fn sync_prs_skips_closed_prs() {
        let mut app = test_app(vec![]);
        let mut pr = test_pr(1, "feature/new");
        pr.state = PrState::Closed;
        app.project_mut().live.user_prs = vec![pr];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert!(app.project().issues.is_empty());
    }

    #[test]
    fn sync_prs_skips_merged_prs() {
        let mut app = test_app(vec![]);
        let mut pr = test_pr(1, "feature/new");
        pr.state = PrState::Merged;
        app.project_mut().live.user_prs = vec![pr];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert!(app.project().issues.is_empty());
    }

    #[test]
    fn sync_prs_skips_main_branch() {
        let mut app = test_app(vec![]);
        app.project_mut().live.user_prs = vec![test_pr(1, "main")];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert!(app.project().issues.is_empty());
    }

    #[test]
    fn sync_prs_dedup_by_branch_match() {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.worktree = Some("bork-1".into());
        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".into(), "feature/thing".into());
        app.project_mut().live.user_prs = vec![test_pr(1, "feature/thing")];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
    }

    #[test]
    fn sync_prs_dedup_by_issue_id_prefix() {
        let issue = test_issue("bork-5", Column::InProgress);
        let mut app = test_app(vec![issue]);
        app.project_mut().live.user_prs = vec![test_pr(1, "bork-5/follow-up")];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
    }

    #[test]
    fn sync_prs_dedup_by_pr_number() {
        let mut issue = test_issue("bork-1", Column::CodeReview);
        issue.github_pr_links.push(crate::types::LinkedGithubPr {
            number: 42,
            imported: false,
            import_source: None,
        });
        let mut app = test_app(vec![issue]);
        app.project_mut().live.user_prs = vec![test_pr(42, "some/branch")];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
    }

    #[test]
    fn sync_prs_reimports_after_delete() {
        let mut app = test_app(vec![]);
        app.project_mut().live.user_prs = vec![test_pr(42, "feature/new")];
        app.project_mut().live.pr_poll_done = true;

        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
        assert!(app.project().issues[0].has_pr_number(42));

        app.project_mut().issues.clear();

        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
        assert!(app.project().issues[0].has_pr_number(42));
    }

    #[test]
    fn sync_prs_multiple_prs_get_unique_ids() {
        let mut app = test_app(vec![]);
        app.project_mut().live.user_prs = vec![
            test_pr(1, "feature/a"),
            test_pr(2, "feature/b"),
            test_pr(3, "feature/c"),
        ];
        app.project_mut().live.pr_poll_done = true;

        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 3);

        let ids: HashSet<&str> = app
            .project_mut()
            .issues
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(ids.len(), 3);
    }

    #[test]
    fn sync_prs_no_duplicate_on_second_call() {
        let mut app = test_app(vec![]);
        app.project_mut().live.user_prs = vec![test_pr(1, "feature/new")];
        app.project_mut().live.pr_poll_done = true;

        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
    }

    #[test]
    fn sync_prs_dedup_by_issue_id_prefix_with_dash() {
        let issue = test_issue("doc-1917", Column::InProgress);
        let mut app = test_app(vec![issue]);
        app.project_mut().live.user_prs = vec![test_pr(1, "DOC-1917-attachment-selection-search")];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
    }

    #[test]
    fn sync_prs_prefix_no_false_match_on_similar_ids() {
        // Issue "bork-1" should NOT match branch "bork-10/something"
        let issue = test_issue("bork-1", Column::InProgress);
        let mut app = test_app(vec![issue]);
        app.project_mut().live.user_prs = vec![test_pr(1, "bork-10/something")];
        app.project_mut().live.pr_poll_done = true;

        assert!(app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 2); // new issue created
    }

    #[test]
    fn sync_prs_prefix_match_is_case_insensitive() {
        let issue = test_issue("BORK-5", Column::InProgress);
        let mut app = test_app(vec![issue]);
        app.project_mut().live.user_prs = vec![test_pr(1, "bork-5/fix")];
        app.project_mut().live.pr_poll_done = true;

        assert!(!app.project_mut().sync_prs_as_issues().0);
        assert_eq!(app.project().issues.len(), 1);
    }

    // ================================================================
    // DialogState: mode cycling (field 3 = mode)
    // ================================================================

    fn claude_dialog() -> DialogState {
        DialogState::new(
            crate::types::AgentKind::Claude,
            crate::types::AgentMode::Plan,
            crate::types::AgentKind::ALL.to_vec(),
            false,
            false,
        )
    }

    fn opencode_dialog() -> DialogState {
        DialogState::new(
            crate::types::AgentKind::OpenCode,
            crate::types::AgentMode::Plan,
            crate::types::AgentKind::ALL.to_vec(),
            false,
            false,
        )
    }

    fn codex_dialog() -> DialogState {
        DialogState::new(
            crate::types::AgentKind::Codex,
            crate::types::AgentMode::Plan,
            crate::types::AgentKind::ALL.to_vec(),
            false,
            false,
        )
    }

    #[test]
    fn dialog_claude_mode_cycles_plan_build_yolo() {
        let mut d = claude_dialog();
        assert_eq!(d.agent_mode, crate::types::AgentMode::Plan);
        d.focused = DialogField::Mode;
        d.push_char(' ');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Build);
        d.push_char(' ');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Yolo);
        d.push_char(' ');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Plan);
    }

    #[test]
    fn dialog_opencode_mode_cycles_plan_build_only() {
        let mut d = opencode_dialog();
        d.focused = DialogField::Mode;
        d.push_char(' ');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Build);
        d.push_char(' ');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Plan);
        d.push_char(' ');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Build);
    }

    #[test]
    fn dialog_codex_mode_cycles_plan_build_yolo() {
        let mut d = codex_dialog();
        d.focused = DialogField::Mode;
        d.push_char(' ');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Build);
        d.push_char(' ');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Yolo);
        d.push_char(' ');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Plan);
    }

    #[test]
    fn dialog_mode_toggle_with_h_and_l_keys() {
        let mut d = claude_dialog();
        d.focused = DialogField::Mode;
        d.push_char('l');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Build);
        d.push_char('h');
        assert_eq!(d.agent_mode, crate::types::AgentMode::Yolo);
    }

    #[test]
    fn dialog_pi_hides_mode_field() {
        let d = DialogState::new(
            crate::types::AgentKind::Pi,
            crate::types::AgentMode::Plan,
            crate::types::AgentKind::ALL.to_vec(),
            false,
            false,
        );
        assert!(!d.ordered_fields().contains(&DialogField::Mode));
        // Pi pins its single mode to Build.
        assert_eq!(d.agent_mode, crate::types::AgentMode::Build);
    }

    #[test]
    fn dialog_cycling_to_pi_resets_mode_to_build() {
        // Start on Claude in Yolo, then cycle agents until we land on Pi.
        let mut d = claude_dialog();
        d.agent_mode = crate::types::AgentMode::Yolo;
        d.focused = DialogField::Agent;

        for _ in 0..crate::types::AgentKind::ALL.len() {
            if d.agent_kind == crate::types::AgentKind::Pi {
                break;
            }
            d.push_char('l');
        }
        assert_eq!(d.agent_kind, crate::types::AgentKind::Pi);
        assert_eq!(d.agent_mode, crate::types::AgentMode::Build);
    }

    #[test]
    fn dialog_new_uses_config_agent_kind() {
        let config = test_config();
        let d = DialogState::new(
            config.agent_kind,
            crate::ops::default_agent_mode(&config, config.agent_kind),
            crate::types::AgentKind::ALL.to_vec(),
            false,
            false,
        );
        assert_eq!(d.agent_kind, crate::types::AgentKind::OpenCode);
    }

    #[test]
    fn dialog_from_issue_preserves_agent_kind() {
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.agent_kind = crate::types::AgentKind::Claude;
        issue.agent_mode = crate::types::AgentMode::Yolo;
        let d =
            DialogState::from_issue(&issue, crate::types::AgentKind::ALL.to_vec(), false, false);
        assert_eq!(d.agent_kind, crate::types::AgentKind::Claude);
        assert_eq!(d.agent_mode, crate::types::AgentMode::Yolo);
    }

    #[test]
    fn dialog_new_defaults_to_agentic_with_title_focused() {
        let d = DialogState::new(
            crate::types::AgentKind::OpenCode,
            crate::types::AgentMode::Plan,
            crate::types::AgentKind::ALL.to_vec(),
            false,
            false,
        );
        assert_eq!(d.kind, IssueKind::Agentic);
        assert_eq!(d.current_field(), DialogField::Title);
    }

    #[test]
    fn dialog_kind_space_cycles_three_kinds() {
        let mut d = opencode_dialog();
        d.focused = DialogField::Kind;
        d.push_char(' ');
        assert_eq!(d.kind, IssueKind::Orchestrator);
        d.push_char(' ');
        assert_eq!(d.kind, IssueKind::NonAgentic);
        d.push_char(' ');
        assert_eq!(d.kind, IssueKind::Agentic);
    }

    #[test]
    fn dialog_kind_h_l_move_and_clamp() {
        let mut d = opencode_dialog();
        d.focused = DialogField::Kind;
        d.push_char('l');
        assert_eq!(d.kind, IssueKind::Orchestrator);
        d.push_char('l');
        assert_eq!(d.kind, IssueKind::NonAgentic);
        d.push_char('l');
        assert_eq!(d.kind, IssueKind::NonAgentic);
        d.push_char('h');
        assert_eq!(d.kind, IssueKind::Orchestrator);
        d.push_char('h');
        assert_eq!(d.kind, IssueKind::Agentic);
        d.push_char('h');
        assert_eq!(d.kind, IssueKind::Agentic);
    }

    #[test]
    fn dialog_orchestrator_hides_github_pr_field_keeps_agent() {
        let mut d = DialogState::new(
            crate::types::AgentKind::OpenCode,
            crate::types::AgentMode::Plan,
            crate::types::AgentKind::ALL.to_vec(),
            true,
            true,
        );
        d.kind = IssueKind::Orchestrator;
        assert_eq!(
            d.ordered_fields(),
            vec![
                DialogField::Kind,
                DialogField::Linear,
                DialogField::LinearProject,
                DialogField::Agent,
                DialogField::Mode,
                DialogField::Title,
                DialogField::Prompt,
            ]
        );
    }

    #[test]
    fn dialog_from_issue_resolves_fork_review_pr() {
        let mut issue = test_issue("bork-1", Column::CodeReview);
        issue.github_pr_links = vec![LinkedGithubPr {
            number: 106,
            imported: true,
            import_source: Some(PrImportSource::ReviewRequested),
        }];
        let d = DialogState::from_issue(&issue, crate::types::AgentKind::ALL.to_vec(), false, true);
        assert_eq!(d.github_prs.len(), 1);
        assert_eq!(d.github_prs[0].number, 106);
    }

    #[test]
    fn dialog_from_orchestrator_issue_focuses_title() {
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.kind = IssueKind::Orchestrator;
        let d = DialogState::from_issue(&issue, crate::types::AgentKind::ALL.to_vec(), true, true);
        assert_eq!(d.current_field(), DialogField::Title);
    }

    #[test]
    fn dialog_prompt_supports_normal_edit_commands() {
        let mut d = DialogState::new(
            crate::types::AgentKind::OpenCode,
            crate::types::AgentMode::Plan,
            crate::types::AgentKind::ALL.to_vec(),
            false,
            false,
        );
        d.focused = DialogField::Prompt;

        for c in "todo note".chars() {
            d.push_char(c);
        }
        assert_eq!(d.prompt_text(), "todo note");

        d.move_cursor_left();
        d.move_cursor_left();
        d.delete_char();
        assert_eq!(d.prompt_text(), "todo nte");

        d.move_cursor_start();
        d.delete_char_forward();
        assert_eq!(d.prompt_text(), "odo nte");

        d.move_cursor_end();
        d.delete_word_backward();
        assert_eq!(d.prompt_text(), "odo ");

        d.clear_to_start();
        assert_eq!(d.prompt_text(), "");
    }

    // ================================================================
    // Column movement + done_at
    // ================================================================

    #[test]
    fn move_issue_right_from_todo_goes_to_in_progress() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Todo)]);
        app.project_mut().cursor.column = Column::Todo;
        app.project_mut().move_issue_right();
        assert_eq!(app.project().issues[0].column, Column::InProgress);
    }

    #[test]
    fn move_issue_right_from_done_stays_in_done() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Done)]);
        app.project_mut().cursor.column = Column::Done;
        app.project_mut().move_issue_right();
        assert_eq!(app.project().issues[0].column, Column::Done);
    }

    #[test]
    fn move_issue_left_from_in_progress_goes_to_todo() {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        app.project_mut().cursor.column = Column::InProgress;
        app.project_mut().move_issue_left();
        assert_eq!(app.project().issues[0].column, Column::Todo);
    }

    #[test]
    fn move_issue_to_done_sets_done_at() {
        let mut app = test_app(vec![test_issue("bork-1", Column::CodeReview)]);
        app.project_mut().cursor.column = Column::CodeReview;
        app.project_mut().move_issue_right();
        assert_eq!(app.project().issues[0].column, Column::Done);
        assert!(app.project().issues[0].done_at.is_some());
    }

    #[test]
    fn move_issue_out_of_done_clears_done_at() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = Some(1700000000);
        let mut app = test_app(vec![issue]);
        app.project_mut().cursor.column = Column::Done;
        app.project_mut().move_issue_left();
        assert_eq!(app.project().issues[0].column, Column::CodeReview);
        assert_eq!(app.project().issues[0].done_at, None);
    }

    #[test]
    fn move_issue_within_non_done_columns_keeps_done_at_none() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Todo)]);
        app.project_mut().cursor.column = Column::Todo;
        app.project_mut().move_issue_right(); // Todo -> InProgress
        assert_eq!(app.project().issues[0].done_at, None);
        app.project_mut().cursor.column = Column::InProgress;
        app.project_mut().move_issue_right(); // InProgress -> CodeReview
        assert_eq!(app.project().issues[0].done_at, None);
    }

    #[test]
    fn backfill_done_at_on_startup() {
        // Legacy issues in Done without done_at should get backfilled on App::new
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = None;
        let app = test_app(vec![issue]);
        assert!(
            app.project().issues[0].done_at.is_some(),
            "Done issue with no done_at should be backfilled on startup"
        );
    }

    #[test]
    fn backfill_does_not_overwrite_existing_done_at() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = Some(1000);
        let app = test_app(vec![issue]);
        assert_eq!(app.project().issues[0].done_at, Some(1000));
    }

    #[test]
    fn backfill_skips_non_done_issues() {
        let mut issue = test_issue("bork-1", Column::Todo);
        issue.done_at = None;
        let app = test_app(vec![issue]);
        assert_eq!(app.project().issues[0].done_at, None);
    }

    #[test]
    fn done_at_timestamp_is_recent() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let mut app = test_app(vec![test_issue("bork-1", Column::CodeReview)]);
        app.project_mut().cursor.column = Column::CodeReview;

        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        app.project_mut().move_issue_right(); // -> Done
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let done_at = app.project().issues[0].done_at.unwrap();
        assert!(
            done_at >= before && done_at <= after,
            "done_at should be a current timestamp"
        );
    }

    // ================================================================
    // Feature 2: Done session TTL - cleanup logic
    // ================================================================

    #[test]
    fn issues_needing_cleanup_with_expired_ttl() {
        // Issue in Done with done_at 600 seconds ago, TTL is 300s, session alive
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = Some(1000);

        let mut app = test_app(vec![issue]);
        app.project_mut().config.done_session_ttl = 300;
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-1".to_string());

        let now = 1600; // 600 seconds after done_at
        let cleanup = app.project().issues_needing_session_cleanup(now);
        assert_eq!(
            cleanup,
            vec![0],
            "Issue with expired TTL should be in cleanup list"
        );
    }

    #[test]
    fn issues_needing_cleanup_with_non_expired_ttl() {
        // Issue in Done with done_at 100 seconds ago, TTL is 300s
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = Some(1500);

        let mut app = test_app(vec![issue]);
        app.project_mut().config.done_session_ttl = 300;
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-1".to_string());

        let now = 1600; // 100 seconds after done_at (< 300 TTL)
        let cleanup = app.project().issues_needing_session_cleanup(now);
        assert!(
            cleanup.is_empty(),
            "Issue within TTL should not be in cleanup list"
        );
    }

    #[test]
    fn issues_needing_cleanup_no_session() {
        // Issue in Done with expired TTL but no active session
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = Some(1000);

        let mut app = test_app(vec![issue]);
        app.project_mut().config.done_session_ttl = 300;
        // No active sessions

        let now = 1600;
        let cleanup = app.project().issues_needing_session_cleanup(now);
        assert!(
            cleanup.is_empty(),
            "Issue with no active session should not need cleanup"
        );
    }

    #[test]
    fn issues_needing_cleanup_not_in_done() {
        // Issue in InProgress should never be in cleanup list
        let issue = test_issue("bork-1", Column::InProgress);

        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-1".to_string());

        let now = 9999999;
        let cleanup = app.project().issues_needing_session_cleanup(now);
        assert!(cleanup.is_empty());
    }

    #[test]
    fn issues_needing_cleanup_no_done_at() {
        // Issue in Done but done_at is None (legacy data)
        let issue = test_issue("bork-1", Column::Done);

        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-1".to_string());

        let now = 9999999;
        let cleanup = app.project().issues_needing_session_cleanup(now);
        assert!(
            cleanup.is_empty(),
            "Issues without done_at should not be cleaned up"
        );
    }

    #[test]
    fn issues_needing_cleanup_multiple_issues() {
        let mut expired = test_issue("bork-1", Column::Done);
        expired.done_at = Some(1000);

        let mut not_expired = test_issue("bork-2", Column::Done);
        not_expired.done_at = Some(1500);

        let in_progress = test_issue("bork-3", Column::InProgress);

        let mut app = test_app(vec![expired, not_expired, in_progress]);
        app.project_mut().config.done_session_ttl = 300;
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-1".to_string());
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-2".to_string());

        let now = 1600;
        let cleanup = app.project().issues_needing_session_cleanup(now);
        assert_eq!(
            cleanup,
            vec![0],
            "Only expired issue should be in cleanup list"
        );
    }

    fn expired_cleanup_app() -> App {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.done_at = Some(1000);
        let mut app = test_app(vec![issue]);
        app.project_mut().config.done_session_ttl = 300;
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-1".to_string());
        app
    }

    #[test]
    fn drive_session_cleanup_first_attempt_kills_and_invalidates() {
        let mut app = expired_cleanup_app();
        let plan = app.project_mut().drive_session_cleanup(1600);

        assert_eq!(plan.kill_sessions, vec!["bork-bork-1".to_string()]);
        assert_eq!(plan.invalidate_issue_ids, vec!["bork-1".to_string()]);
        assert!(plan.give_up_messages.is_empty());
        assert!(plan.needs_redraw);
        // Session removed optimistically; attempt counter recorded.
        assert!(!app.project().live.active_sessions.contains("bork-bork-1"));
        assert_eq!(
            app.project().live.cleanup_attempts.get("bork-bork-1"),
            Some(&1)
        );
    }

    #[test]
    fn drive_session_cleanup_caps_retries_and_surfaces_error() {
        let mut app = expired_cleanup_app();
        // An undying session: every tmux poll keeps reporting it.
        let alive: HashSet<String> = ["bork-bork-1".to_string()].into_iter().collect();

        // Model the real cadence: `drive_session_cleanup` runs every 50ms tick
        // and optimistically removes the session, but only the ~2s tmux poll
        // (apply_session_poll) re-adds it and is allowed to reset the counter.
        let mut kills = 0;
        let mut give_up_seen = false;
        for _ in 0..(MAX_CLEANUP_ATTEMPTS + 3) {
            app.project_mut().apply_session_poll(&alive);
            let plan = app.project_mut().drive_session_cleanup(1600);
            kills += plan.kill_sessions.len();
            give_up_seen = give_up_seen || !plan.give_up_messages.is_empty();
        }

        assert_eq!(
            kills as u32, MAX_CLEANUP_ATTEMPTS,
            "kill threads must be capped at MAX_CLEANUP_ATTEMPTS"
        );
        assert!(
            give_up_seen,
            "a give-up error must be surfaced once the cap is hit"
        );
        assert_eq!(
            app.project().live.cleanup_attempts.get("bork-bork-1"),
            Some(&MAX_CLEANUP_ATTEMPTS)
        );
    }

    #[test]
    fn drive_session_cleanup_counter_survives_inter_poll_ticks() {
        // Regression: the optimistic `active_sessions` removal must NOT reset
        // the attempt counter on the 50ms ticks between ~2s tmux polls, or an
        // undying session would be killed forever and never hit the cap.
        let mut app = expired_cleanup_app();
        let alive: HashSet<String> = ["bork-bork-1".to_string()].into_iter().collect();

        // Poll + first kill attempt.
        app.project_mut().apply_session_poll(&alive);
        app.project_mut().drive_session_cleanup(1600);
        assert_eq!(
            app.project().live.cleanup_attempts.get("bork-bork-1"),
            Some(&1)
        );

        // Several inter-poll ticks with no fresh poll: the session is absent
        // from active_sessions (optimistically removed) but the counter must
        // persist because only a poll may reset it.
        for _ in 0..40 {
            let plan = app.project_mut().drive_session_cleanup(1600);
            assert!(plan.kill_sessions.is_empty(), "no re-kill between polls");
        }
        assert_eq!(
            app.project().live.cleanup_attempts.get("bork-bork-1"),
            Some(&1),
            "counter must survive inter-poll ticks"
        );
    }

    #[test]
    fn apply_session_poll_resets_counter_when_session_dies() {
        let mut app = expired_cleanup_app();
        let alive: HashSet<String> = ["bork-bork-1".to_string()].into_iter().collect();
        app.project_mut().apply_session_poll(&alive);
        app.project_mut().drive_session_cleanup(1600);
        assert_eq!(
            app.project().live.cleanup_attempts.get("bork-bork-1"),
            Some(&1)
        );

        // A fresh poll confirms the session genuinely died: counter clears.
        // (active_sessions was already emptied by the optimistic removal, so the
        // set itself is unchanged; the counter reset is the observable effect.)
        app.project_mut().apply_session_poll(&HashSet::new());
        assert!(
            app.project().live.cleanup_attempts.is_empty(),
            "attempt counter must clear once the poll confirms the session is gone"
        );
    }

    #[test]
    fn issues_needing_cleanup_skips_capped_session() {
        let mut app = expired_cleanup_app();
        app.project_mut()
            .live
            .cleanup_attempts
            .insert("bork-bork-1".to_string(), MAX_CLEANUP_ATTEMPTS);

        let cleanup = app.project().issues_needing_session_cleanup(1600);
        assert!(
            cleanup.is_empty(),
            "a session at the attempt cap must not re-qualify for cleanup"
        );
    }

    // ================================================================
    // Feature 3: Git polling - worktree_poll_classes (adaptive cadence)
    // ================================================================

    #[test]
    fn worktree_poll_classes_maps_columns_to_classes() {
        let mut in_prog = test_issue("bork-1", Column::InProgress);
        in_prog.worktree = Some("bork-1".into());
        let mut review = test_issue("bork-2", Column::CodeReview);
        review.worktree = Some("bork-2".into());
        let mut done = test_issue("bork-3", Column::Done);
        done.worktree = Some("bork-3".into());
        let app = test_app(vec![in_prog, review, done]);
        let classes = app.project().worktree_poll_classes();
        assert_eq!(classes.get("bork-1"), Some(&PollClass::Hot));
        assert_eq!(classes.get("bork-2"), Some(&PollClass::Cold));
        assert_eq!(classes.get("bork-3"), Some(&PollClass::Skip));
    }

    #[test]
    fn worktree_poll_classes_skips_issues_without_worktree() {
        let app = test_app(vec![test_issue("bork-99", Column::Done)]);
        assert!(app.project().worktree_poll_classes().is_empty());
    }

    #[test]
    fn worktree_poll_classes_takes_highest_priority_on_shared_worktree() {
        // A worktree shared by a Done and an In-Progress issue stays Hot.
        let mut done = test_issue("bork-1", Column::Done);
        done.worktree = Some("shared".into());
        let mut in_prog = test_issue("bork-2", Column::InProgress);
        in_prog.worktree = Some("shared".into());
        let app = test_app(vec![done, in_prog]);
        let classes = app.project().worktree_poll_classes();
        assert_eq!(classes.get("shared"), Some(&PollClass::Hot));
    }

    // ================================================================
    // Feature 3: Git polling - freeze/unfreeze worktree status
    // ================================================================

    #[test]
    fn freeze_worktree_copies_current_status() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.worktree = Some("bork-1".into());
        let mut app = test_app(vec![issue]);
        app.project_mut().live.worktree_statuses.insert(
            "bork-1".to_string(),
            WorktreeStatus {
                staged: 3,
                unstaged: 5,
            },
        );
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1".to_string(), "feature/test".to_string());

        app.project_mut().freeze_worktree_status("bork-1");

        assert!(app
            .project()
            .live
            .frozen_worktree_statuses
            .contains_key("bork-1"));
        let frozen = &app.project().live.frozen_worktree_statuses["bork-1"];
        assert_eq!(frozen.staged, 3);
        assert_eq!(frozen.unstaged, 5);
        assert_eq!(
            app.project_mut()
                .live
                .frozen_worktree_branches
                .get("bork-1"),
            Some(&"feature/test".to_string())
        );
    }

    #[test]
    fn unfreeze_worktree_removes_from_frozen() {
        let mut app = test_app(vec![]);
        app.project_mut().live.frozen_worktree_statuses.insert(
            "bork-1".to_string(),
            WorktreeStatus {
                staged: 1,
                unstaged: 2,
            },
        );
        app.project_mut()
            .live
            .frozen_worktree_branches
            .insert("bork-1".to_string(), "main".to_string());

        app.project_mut().unfreeze_worktree_status("bork-1");

        assert!(!app
            .project()
            .live
            .frozen_worktree_statuses
            .contains_key("bork-1"));
        assert!(!app
            .project()
            .live
            .frozen_worktree_branches
            .contains_key("bork-1"));
    }

    #[test]
    fn worktree_status_for_done_issue_uses_frozen() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.worktree = Some("bork-1".into());
        let mut app = test_app(vec![issue]);

        app.project_mut().live.frozen_worktree_statuses.insert(
            "bork-1".to_string(),
            WorktreeStatus {
                staged: 2,
                unstaged: 4,
            },
        );

        let status = app
            .project()
            .worktree_status_for(&app.project().issues[0].clone());
        assert!(status.is_some(), "Done issue should get frozen status");
        let status = status.unwrap();
        assert_eq!(status.staged, 2);
        assert_eq!(status.unstaged, 4);
    }

    #[test]
    fn worktree_status_for_non_done_issue_uses_live() {
        let mut issue = test_issue("bork-1", Column::InProgress);
        issue.worktree = Some("bork-1".into());
        let mut app = test_app(vec![issue]);

        app.project_mut().live.worktree_statuses.insert(
            "bork-1".to_string(),
            WorktreeStatus {
                staged: 1,
                unstaged: 0,
            },
        );
        app.project_mut().live.frozen_worktree_statuses.insert(
            "bork-1".to_string(),
            WorktreeStatus {
                staged: 99,
                unstaged: 99,
            },
        );

        let status = app
            .project()
            .worktree_status_for(&app.project().issues[0].clone());
        assert!(status.is_some());
        assert_eq!(
            status.unwrap().staged,
            1,
            "Should use live status, not frozen"
        );
    }

    #[test]
    fn branch_for_done_issue_uses_frozen() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.worktree = Some("bork-1".into());
        let mut app = test_app(vec![issue]);

        app.project_mut()
            .live
            .frozen_worktree_branches
            .insert("bork-1".to_string(), "feature/done".to_string());

        let branch = app.project().branch_for(&app.project().issues[0].clone());
        assert_eq!(
            branch,
            Some("feature/done"),
            "Done issue should get frozen branch"
        );
    }

    #[test]
    fn branch_for_skips_fork_pr_branches() {
        let mut issue = test_issue("bork-1", Column::CodeReview);
        issue.github_pr_links = vec![LinkedGithubPr {
            number: 106,
            imported: true,
            import_source: Some(PrImportSource::ReviewRequested),
        }];
        let mut app = test_app(vec![issue]);
        let mut pr = test_pr(106, "linear-api-fallback");
        pr.is_cross_repository = true;
        app.project_mut().live.review_requested_prs = vec![pr];

        let branch = app.project().branch_for(&app.project().issues[0].clone());
        assert_eq!(branch, None, "Fork PR branch does not exist locally");
    }

    // ================================================================
    // Existing logic: resolved_agent_status
    // ================================================================

    #[test]
    fn resolved_status_alive_with_status_file() {
        let issue = test_issue("bork-1", Column::InProgress);
        let mut app = test_app(vec![issue.clone()]);
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-1".to_string());
        app.project_mut().live.agent_statuses.insert(
            "bork-bork-1".to_string(),
            AgentStatusInfo {
                status: AgentStatus::Busy,
                activity: Some("Edit".to_string()),
                updated_at: 0,
                ..Default::default()
            },
        );
        assert_eq!(
            app.project().resolved_agent_status(&issue),
            AgentStatus::Busy
        );
    }

    #[test]
    fn resolved_status_dead_with_stale_status_file() {
        let issue = test_issue("bork-1", Column::InProgress);
        let mut app = test_app(vec![issue.clone()]);
        // Status file says Busy but session is not alive
        app.project_mut().live.agent_statuses.insert(
            "bork-bork-1".to_string(),
            AgentStatusInfo {
                status: AgentStatus::Busy,
                activity: None,
                updated_at: 0,
                ..Default::default()
            },
        );
        assert_eq!(
            app.project().resolved_agent_status(&issue),
            AgentStatus::Stopped
        );
    }

    #[test]
    fn resolved_status_alive_no_status_file() {
        let issue = test_issue("bork-1", Column::InProgress);
        let mut app = test_app(vec![issue.clone()]);
        app.project_mut()
            .live
            .active_sessions
            .insert("bork-bork-1".to_string());
        assert_eq!(
            app.project().resolved_agent_status(&issue),
            AgentStatus::Idle
        );
    }

    const SESSION: &str = "bork-bork-1";

    /// bork-1 with a live session created at 1000s whose agent last
    /// reported `status` at `updated_at` seconds.
    fn app_with_session(status: Option<(AgentStatus, u64)>) -> App {
        let mut app = test_app(vec![test_issue("bork-1", Column::InProgress)]);
        let live = &mut app.project_mut().live;
        live.active_sessions.insert(SESSION.to_string());
        if let Some((status, updated_at)) = status {
            live.agent_statuses.insert(
                SESSION.to_string(),
                AgentStatusInfo {
                    status,
                    activity: Some("Bash".to_string()),
                    updated_at: updated_at * 1000,
                    ..Default::default()
                },
            );
        }
        app
    }

    fn poll_at(at: u64, exited: bool) -> crate::external::mux::SessionPoll {
        crate::external::mux::SessionPoll {
            names: HashSet::from([SESSION.to_string()]),
            created: HashMap::from([(SESSION.to_string(), 1000)]),
            exited: exited.then(|| SESSION.to_string()).into_iter().collect(),
            at,
            ..Default::default()
        }
    }

    fn status_of(app: &App) -> AgentStatus {
        app.project()
            .resolved_agent_status(&app.project().issues[0])
    }

    #[test]
    fn a_status_left_by_an_earlier_session_is_not_shown() {
        let mut app = app_with_session(Some((AgentStatus::WaitingPermission, 900)));
        assert!(app.project_mut().apply_session_facts(&poll_at(1100, false)));

        assert_eq!(status_of(&app), AgentStatus::Unknown);
        assert_eq!(app.project().attention_count(), 0);
    }

    #[test]
    fn a_busy_status_left_by_an_earlier_session_is_not_a_quiet_agent() {
        let mut app = app_with_session(Some((AgentStatus::Busy, 900)));
        app.project_mut()
            .apply_session_facts(&poll_at(900 + 3 * 3600, false));
        let issue = app.project().issues[0].clone();

        assert_eq!(status_of(&app), AgentStatus::Unknown);
        assert_eq!(app.project().agent_quiet_for(&issue), None);
    }

    #[test]
    fn a_long_turn_stays_busy_where_the_session_poll_has_no_session_facts() {
        // Rex reports a status when it changes, not on every tool call.
        let mut app = app_with_session(Some((AgentStatus::Busy, 2000)));
        let rex_poll = crate::external::mux::SessionPoll {
            names: HashSet::from([SESSION.to_string()]),
            at: 2000 + 3 * 3600,
            ..Default::default()
        };
        app.project_mut().apply_session_facts(&rex_poll);

        assert_eq!(status_of(&app), AgentStatus::Busy);
    }

    #[test]
    fn a_status_reported_by_this_session_is_shown() {
        let mut app = app_with_session(Some((AgentStatus::WaitingPermission, 1000)));
        assert!(!app.project_mut().apply_session_facts(&poll_at(1100, false)));

        assert_eq!(status_of(&app), AgentStatus::WaitingPermission);
    }

    #[test]
    fn an_exited_agent_overrides_its_last_status_and_does_not_need_you() {
        let mut app = app_with_session(Some((AgentStatus::WaitingPermission, 1050)));
        assert_eq!(app.project().attention_count(), 1);

        assert!(app.project_mut().apply_session_facts(&poll_at(1100, true)));

        assert_eq!(status_of(&app), AgentStatus::Exited);
        assert_eq!(app.project().attention_count(), 0);
    }

    #[test]
    fn a_live_session_that_never_reported_is_unknown() {
        let mut app = app_with_session(None);
        app.project_mut().apply_session_facts(&poll_at(1100, false));
        assert_eq!(status_of(&app), AgentStatus::Unknown);

        // Cursor has no status hooks, so silence says nothing.
        app.project_mut().issues[0].agent_kind = AgentKind::Cursor;
        assert_eq!(status_of(&app), AgentStatus::Idle);
    }

    #[test]
    fn a_busy_agent_silent_for_half_an_hour_is_unknown_not_idle() {
        let mut app = app_with_session(Some((AgentStatus::Busy, 2000)));
        let issue = app.project().issues[0].clone();

        app.project_mut()
            .apply_session_facts(&poll_at(2000 + 29 * 60, false));
        assert_eq!(status_of(&app), AgentStatus::Busy);
        assert_eq!(app.project().agent_quiet_for(&issue), None);

        assert!(app
            .project_mut()
            .apply_session_facts(&poll_at(2000 + 30 * 60, false)));
        assert_eq!(status_of(&app), AgentStatus::Unknown);
        assert_eq!(app.project().agent_quiet_for(&issue), Some(30 * 60));
    }

    #[test]
    fn an_idle_agent_never_goes_unknown_with_age() {
        let mut app = app_with_session(Some((AgentStatus::Idle, 2000)));
        app.project_mut()
            .apply_session_facts(&poll_at(2000 + 86_400, false));

        assert_eq!(status_of(&app), AgentStatus::Idle);
    }

    #[test]
    fn resolved_status_dead_no_status_file() {
        let issue = test_issue("bork-1", Column::InProgress);
        let app = test_app(vec![issue.clone()]);
        assert_eq!(
            app.project().resolved_agent_status(&issue),
            AgentStatus::Stopped
        );
    }

    // ================================================================
    // Existing logic: next_issue_id
    // ================================================================

    #[test]
    fn next_issue_id_increments() {
        let app = test_app(vec![
            test_issue("bork-1", Column::Todo),
            test_issue("bork-3", Column::InProgress),
        ]);
        assert_eq!(app.project().next_issue_id(), "bork-4");
    }

    #[test]
    fn next_issue_id_starts_at_one() {
        let app = test_app(vec![]);
        assert_eq!(app.project().next_issue_id(), "bork-1");
    }

    // ================================================================
    // Existing logic: issues_in_column
    // ================================================================

    #[test]
    fn issues_in_column_filters_correctly() {
        let app = test_app(vec![
            test_issue("bork-1", Column::Todo),
            test_issue("bork-2", Column::InProgress),
            test_issue("bork-3", Column::Todo),
        ]);
        let todo = app.project().issues_in_column(Column::Todo);
        assert_eq!(todo.len(), 2);
        assert_eq!(todo[0].1.id, "bork-1");
        assert_eq!(todo[1].1.id, "bork-3");
    }

    // ================================================================
    // Search: issues_in_column filtering
    // ================================================================

    #[test]
    fn search_filters_issues_by_title() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login bug", Column::Todo),
            test_issue_titled("bork-2", "Add dark mode", Column::Todo),
            test_issue_titled("bork-3", "Fix logout crash", Column::Todo),
        ]);
        app.set_search_query("fix");
        let results = app.project().issues_in_column(Column::Todo);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].1.id, "bork-1");
        assert_eq!(results[1].1.id, "bork-3");
    }

    #[test]
    fn search_is_case_insensitive() {
        let mut app = test_app(vec![test_issue_titled(
            "bork-1",
            "Fix Login Bug",
            Column::Todo,
        )]);
        app.set_search_query("fix login");
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);

        app.set_search_query("FIX LOGIN");
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);
    }

    #[test]
    fn search_matches_issue_id() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login bug", Column::Todo),
            test_issue_titled("bork-2", "Add dark mode", Column::Todo),
        ]);
        app.set_search_query("bork-2");
        let results = app.project().issues_in_column(Column::Todo);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1.id, "bork-2");
    }

    #[test]
    fn search_matches_partial_id() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-12", "Add feature", Column::Todo),
        ]);
        app.set_search_query("bork-1");
        let results = app.project().issues_in_column(Column::Todo);
        assert_eq!(results.len(), 2, "bork-1 and bork-12 both contain 'bork-1'");
    }

    #[test]
    fn search_empty_query_returns_all() {
        let mut app = test_app(vec![
            test_issue("bork-1", Column::Todo),
            test_issue("bork-2", Column::Todo),
        ]);
        app.set_search_query("");
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 2);
    }

    #[test]
    fn search_no_matches_returns_empty() {
        let mut app = test_app(vec![test_issue_titled(
            "bork-1",
            "Fix login bug",
            Column::Todo,
        )]);
        app.set_search_query("zzzzz");
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 0);
    }

    #[test]
    fn collapsed_done_is_skipped_by_column_navigation() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Done)]);
        app.project_mut().cursor.column = Column::CodeReview;
        app.toggle_collapse_done();

        app.project_mut().jump_column_right();
        assert_eq!(app.project().cursor.column, Column::CodeReview);

        app.toggle_collapse_done();
        app.project_mut().jump_column_right();
        assert_eq!(app.project().cursor.column, Column::Done);
    }

    #[test]
    fn collapsing_done_moves_the_cursor_out_of_it() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Done)]);
        app.project_mut().cursor.column = Column::Done;

        app.toggle_collapse_done();

        assert_eq!(app.project().cursor.column, Column::CodeReview);
    }

    #[test]
    fn search_expands_collapsed_done_and_selects_a_match_there() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Add feature", Column::Todo),
            test_issue_titled("bork-2", "Fix timeout", Column::Done),
        ]);
        let ctx = app.action_context();
        app.toggle_collapse_done();
        assert!(app.project().filter.done_collapsed());

        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        app.search_push_char('x', &ctx);
        app.close_overlay();

        assert!(!app.project().filter.done_collapsed());
        assert_eq!(app.project().selected_issue().unwrap().id, "bork-2");
    }

    #[test]
    fn clearing_the_search_collapses_done_again() {
        let mut app = test_app(vec![test_issue_titled(
            "bork-1",
            "Fix timeout",
            Column::Done,
        )]);
        let ctx = app.action_context();
        app.toggle_collapse_done();
        app.start_search();
        app.search_push_char('f', &ctx);
        app.close_overlay();
        assert_eq!(app.project().cursor.column, Column::Done);

        app.clear_search(&ctx);

        assert!(app.project().filter.done_collapsed());
        assert_eq!(app.project().cursor.column, Column::CodeReview);
    }

    #[test]
    fn an_external_board_change_keeps_the_cursor_on_a_search_match_in_done() {
        let done = test_issue_titled("bork-1", "Fix timeout", Column::Done);
        let mut app = test_app(vec![done.clone()]);
        let ctx = app.action_context();
        app.toggle_collapse_done();
        app.start_search();
        app.search_push_char('f', &ctx);
        app.close_overlay();

        app.project_mut().merge_external_state(AppState {
            issues: vec![done, test_issue("bork-2", Column::Todo)],
            ..AppState::default()
        });

        assert_eq!(app.project().cursor.column, Column::Done);
    }

    #[test]
    fn deleting_the_last_search_character_moves_the_cursor_out_of_collapsed_done() {
        let mut app = test_app(vec![test_issue_titled("bork-1", "Fix", Column::Done)]);
        let ctx = app.action_context();
        app.toggle_collapse_done();
        app.start_search();
        app.search_push_char('f', &ctx);

        app.search_delete_char(&ctx);

        assert_eq!(app.project().cursor.column, Column::CodeReview);
    }

    #[test]
    fn search_filters_across_columns() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-2", "Fix crash", Column::InProgress),
            test_issue_titled("bork-3", "Add feature", Column::Todo),
            test_issue_titled("bork-4", "Fix timeout", Column::Done),
        ]);
        app.set_search_query("fix");
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);
        assert_eq!(app.project().issues_in_column(Column::InProgress).len(), 1);
        assert_eq!(app.project().issues_in_column(Column::CodeReview).len(), 0);
        assert_eq!(app.project().issues_in_column(Column::Done).len(), 1);
    }

    #[test]
    fn search_preserves_global_indices() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Add feature", Column::Todo),
            test_issue_titled("bork-2", "Fix bug", Column::Todo),
            test_issue_titled("bork-3", "Fix crash", Column::Todo),
        ]);
        app.set_search_query("fix");
        let results = app.project().issues_in_column(Column::Todo);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, 1, "global index of bork-2 should be 1");
        assert_eq!(results[1].0, 2, "global index of bork-3 should be 2");
    }

    // ================================================================
    // Search: start_search
    // ================================================================

    #[test]
    fn start_search_preserves_existing_query() {
        let mut app = test_app(vec![]);
        app.set_search_query("fix");
        app.close_overlay();
        assert_eq!(app.input_mode(), InputMode::Normal);

        app.start_search();
        assert_eq!(app.input_mode(), InputMode::Search);
        assert_eq!(
            app.search_query(),
            "fix",
            "/ should preserve existing query"
        );
    }

    // ================================================================
    // Search: confirm_search
    // ================================================================

    #[test]
    fn confirm_search_returns_to_normal_with_filter_active() {
        let mut app = test_app(vec![test_issue_titled("bork-1", "Fix login", Column::Todo)]);
        let ctx = app.action_context();
        app.start_search();
        app.search_push_char('f', &ctx);
        app.close_overlay();
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert_eq!(
            app.search_query(),
            "f",
            "filter should remain after confirm"
        );
    }

    // ================================================================
    // Search: cancel_search
    // ================================================================

    #[test]
    fn cancel_search_clears_query_and_returns_to_normal() {
        let mut app = test_app(vec![]);
        let ctx = app.action_context();
        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        app.cancel_search();
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert!(app.search_query().is_empty());
    }

    // ================================================================
    // Search: clear_search (Esc in normal mode)
    // ================================================================

    #[test]
    fn clear_search_removes_active_filter() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-2", "Add feature", Column::Todo),
        ]);
        app.set_search_query("fix");
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);

        let ctx = app.action_context();
        app.clear_search(&ctx);
        assert!(app.search_query().is_empty());
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 2);
    }

    #[test]
    fn clear_search_noop_when_no_filter() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Todo)]);
        let ctx = app.action_context();
        app.clear_search(&ctx);
        assert!(app.search_query().is_empty());
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);
    }

    // ================================================================
    // Search: has_active_search
    // ================================================================

    #[test]
    fn has_active_search_false_when_empty() {
        let app = test_app(vec![]);
        assert!(!app.has_active_search());
    }

    #[test]
    fn has_active_search_true_when_query_set() {
        let mut app = test_app(vec![]);
        app.set_search_query("test");
        assert!(app.has_active_search());
    }

    // ================================================================
    // Search: search_push_char + auto-focus first match
    // ================================================================

    #[test]
    fn search_push_char_appends_to_query() {
        let mut app = test_app(vec![test_issue_titled("bork-1", "Fix bug", Column::Todo)]);
        let ctx = app.action_context();
        app.start_search();
        app.search_push_char('f', &ctx);
        assert_eq!(app.search_query(), "f");
        app.search_push_char('i', &ctx);
        assert_eq!(app.search_query(), "fi");
        app.search_push_char('x', &ctx);
        assert_eq!(app.search_query(), "fix");
    }

    #[test]
    fn search_auto_focuses_first_match_column() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Add feature", Column::Todo),
            test_issue_titled("bork-2", "Fix bug", Column::InProgress),
        ]);
        let ctx = app.action_context();
        app.project_mut().cursor.column = Column::Todo;
        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        app.search_push_char('x', &ctx);

        assert_eq!(
            app.project_mut().cursor.column.index(),
            1,
            "should focus InProgress where the match is"
        );
        assert_eq!(app.project().cursor.rows[1], 0);
    }

    #[test]
    fn search_auto_focus_skips_empty_columns() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Add feature", Column::Todo),
            test_issue_titled("bork-2", "Deploy fix", Column::Done),
        ]);
        let ctx = app.action_context();
        app.project_mut().cursor.column = Column::Todo;
        app.start_search();
        app.search_push_char('d', &ctx);
        app.search_push_char('e', &ctx);

        assert_eq!(
            app.project_mut().cursor.column.index(),
            3,
            "should skip empty columns and focus Done"
        );
    }

    #[test]
    fn search_auto_focus_stays_when_current_column_has_matches() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-2", "Fix crash", Column::InProgress),
        ]);
        let ctx = app.action_context();
        app.project_mut().cursor.column = Column::Todo;
        app.start_search();
        app.search_push_char('f', &ctx);

        assert_eq!(
            app.project_mut().cursor.column.index(),
            0,
            "Todo has a match so focus should be on first column with matches"
        );
    }

    // ================================================================
    // Search: search_delete_char
    // ================================================================

    #[test]
    fn search_delete_char_removes_last_char() {
        let mut app = test_app(vec![test_issue_titled("bork-1", "Fix bug", Column::Todo)]);
        let ctx = app.action_context();
        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        app.search_push_char('x', &ctx);
        app.search_delete_char(&ctx);
        assert_eq!(app.search_query(), "fi");
    }

    #[test]
    fn search_backspace_on_empty_cancels_search() {
        let mut app = test_app(vec![]);
        let ctx = app.action_context();
        app.start_search();
        assert_eq!(app.input_mode(), InputMode::Search);

        app.search_delete_char(&ctx);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert!(app.search_query().is_empty());
    }

    #[test]
    fn search_backspace_on_single_char_stays_in_search() {
        let mut app = test_app(vec![test_issue_titled("bork-1", "Fix bug", Column::Todo)]);
        let ctx = app.action_context();
        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_delete_char(&ctx);

        assert_eq!(app.input_mode(), InputMode::Search);
        assert!(app.search_query().is_empty());
    }

    #[test]
    fn search_delete_char_refocuses_first_match() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Add feature", Column::Todo),
            test_issue_titled("bork-2", "Add dark mode", Column::InProgress),
        ]);
        let ctx = app.action_context();
        app.start_search();
        // Type "add f" — only matches "Add feature" in Todo
        for c in "add f".chars() {
            app.search_push_char(c, &ctx);
        }
        assert_eq!(app.project().cursor.column, Column::Todo);

        // Delete "f" — now "add" matches both columns
        app.search_delete_char(&ctx);
        assert_eq!(
            app.project().cursor.column.index(),
            0,
            "first match is still in Todo"
        );
    }

    // ================================================================
    // Search: clamp_all_rows during search
    // ================================================================

    #[test]
    fn search_clamps_row_when_filtered_list_shrinks() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-2", "Fix crash", Column::Todo),
            test_issue_titled("bork-3", "Add feature", Column::Todo),
        ]);
        let ctx = app.action_context();
        app.project_mut().cursor.column = Column::Todo;
        app.project_mut().cursor.rows[0] = 2; // selecting "Add feature"

        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        app.search_push_char('x', &ctx);

        // Only 2 results remain (bork-1 and bork-2), row 2 is out of bounds
        let count = app.project().issues_in_column(Column::Todo).len();
        assert_eq!(count, 2);
        assert!(
            app.project_mut().cursor.rows[0] < count,
            "row should be clamped to valid range"
        );
    }

    #[test]
    fn search_clamps_row_to_zero_when_column_empty() {
        let mut app = test_app(vec![test_issue_titled("bork-1", "Fix login", Column::Todo)]);
        let ctx = app.action_context();
        app.project_mut().cursor.column = Column::Todo;
        app.project_mut().cursor.rows[0] = 0;

        app.start_search();
        app.search_push_char('z', &ctx);
        app.search_push_char('z', &ctx);

        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 0);
        assert_eq!(app.project().cursor.rows[0], 0);
    }

    // ================================================================
    // Search: full interaction flow
    // ================================================================

    #[test]
    fn search_full_flow_type_confirm_clear() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-2", "Add feature", Column::InProgress),
        ]);
        let ctx = app.action_context();

        // Start search
        app.start_search();
        assert_eq!(app.input_mode(), InputMode::Search);

        // Type query
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        app.search_push_char('x', &ctx);
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);
        assert_eq!(app.project().issues_in_column(Column::InProgress).len(), 0);

        // Confirm — filter stays, back to normal
        app.close_overlay();
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert_eq!(app.search_query(), "fix");
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);

        // Clear — all issues visible again
        app.clear_search(&ctx);
        assert!(app.search_query().is_empty());
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);
        assert_eq!(app.project().issues_in_column(Column::InProgress).len(), 1);
    }

    #[test]
    fn search_full_flow_type_cancel() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-2", "Add feature", Column::Todo),
        ]);
        let ctx = app.action_context();

        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);

        // Cancel — clears query, all issues back
        app.cancel_search();
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert!(app.search_query().is_empty());
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 2);
    }

    #[test]
    fn search_reenter_preserves_and_refines_query() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login bug", Column::Todo),
            test_issue_titled("bork-2", "Fix logout crash", Column::Todo),
        ]);
        let ctx = app.action_context();

        // First search: "fix"
        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        app.search_push_char('x', &ctx);
        app.close_overlay();
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 2);

        // Re-enter: query still "fix", refine to "fix log"
        app.start_search();
        assert_eq!(app.search_query(), "fix");
        app.search_push_char(' ', &ctx);
        app.search_push_char('l', &ctx);
        app.search_push_char('o', &ctx);
        app.search_push_char('g', &ctx);
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 2);

        // Refine further to "fix login"
        app.search_push_char('i', &ctx);
        app.search_push_char('n', &ctx);
        assert_eq!(app.project().issues_in_column(Column::Todo).len(), 1);
        assert_eq!(
            app.project().issues_in_column(Column::Todo)[0].1.id,
            "bork-1"
        );
    }

    #[test]
    fn search_selected_issue_works_with_filter() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Add feature", Column::Todo),
            test_issue_titled("bork-2", "Fix bug", Column::Todo),
            test_issue_titled("bork-3", "Fix crash", Column::Todo),
        ]);
        app.project_mut().cursor.column = Column::Todo;

        app.set_search_query("fix");
        app.project_mut().clamp_all_rows();
        app.project_mut().cursor.rows[0] = 0;

        let issue = app
            .project()
            .selected_issue()
            .expect("should have selected issue");
        assert_eq!(issue.id, "bork-2", "first filtered result should be bork-2");

        app.project_mut().cursor.rows[0] = 1;
        let issue = app
            .project()
            .selected_issue()
            .expect("should have selected issue");
        assert_eq!(
            issue.id, "bork-3",
            "second filtered result should be bork-3"
        );
    }

    #[test]
    fn search_selected_issue_index_returns_global_index() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Add feature", Column::Todo),
            test_issue_titled("bork-2", "Fix bug", Column::Todo),
        ]);
        app.project_mut().cursor.column = Column::Todo;

        app.set_search_query("fix");
        app.project_mut().clamp_all_rows();
        app.project_mut().cursor.rows[0] = 0;

        let idx = app
            .project()
            .selected_issue_index()
            .expect("should have index");
        assert_eq!(idx, 1, "global index of 'Fix bug' is 1, not 0");
    }

    // ================================================================
    // Search: expanded field matching (linear, branch, PR title)
    // ================================================================

    #[test]
    fn linear_url_prefers_the_stored_url() {
        let app = test_app(vec![]);
        let link = LinkedLinear {
            url: "https://linear.app/acme/issue/VIL-1/some-title".into(),
            ..LinkedLinear::bare("VIL-1")
        };
        assert_eq!(
            app.project().linear_url(&link).as_deref(),
            Some("https://linear.app/acme/issue/VIL-1/some-title")
        );
    }

    #[test]
    fn linear_url_for_a_cli_link_uses_the_polled_issue() {
        let mut app = test_app(vec![]);
        app.project_mut().live.linear_issues = vec![test_linear_issue("id", "VIL-7", "Polled")];
        assert_eq!(
            app.project()
                .linear_url(&LinkedLinear::bare("vil-7"))
                .as_deref(),
            Some("https://linear.app/test/issue/VIL-7")
        );
    }

    #[test]
    fn linear_url_for_a_cli_link_borrows_the_workspace_of_a_known_url() {
        let mut other = test_issue("bork-1", Column::Todo);
        other.linear_links.push(LinkedLinear {
            url: "https://linear.app/acme/issue/VIL-1/some-title".into(),
            ..LinkedLinear::bare("VIL-1")
        });
        let app = test_app(vec![other]);
        assert_eq!(
            app.project()
                .linear_url(&LinkedLinear::bare("ENG-22"))
                .as_deref(),
            Some("https://linear.app/acme/issue/ENG-22")
        );
    }

    #[test]
    fn linear_url_is_unknown_without_any_linear_url_to_go_by() {
        let app = test_app(vec![]);
        assert_eq!(app.project().linear_url(&LinkedLinear::bare("VIL-1")), None);
    }

    #[test]
    fn search_matches_linear_identifier() {
        let mut issue = test_issue_titled("bork-1", "Some feature", Column::Todo);
        issue.linear_links.push(crate::types::LinkedLinear {
            id: "uuid".into(),
            identifier: "VIL-123".into(),
            url: "https://linear.app/issue/VIL-123".into(),
            imported: false,
        });
        let mut app = test_app(vec![issue]);
        let results = searched(&mut app, Column::Todo, "vil-123");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1.id, "bork-1");
    }

    #[test]
    fn search_matches_partial_linear_identifier() {
        let mut issue = test_issue_titled("bork-1", "Some feature", Column::Todo);
        issue.linear_links.push(crate::types::LinkedLinear {
            id: "uuid".into(),
            identifier: "VIL-123".into(),
            url: "https://linear.app/issue/VIL-123".into(),
            imported: false,
        });
        let mut app = test_app(vec![issue]);
        let results = searched(&mut app, Column::Todo, "vil");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_linear_identifier_case_insensitive() {
        let mut issue = test_issue_titled("bork-1", "Some feature", Column::Todo);
        issue.linear_links.push(crate::types::LinkedLinear {
            id: "uuid".into(),
            identifier: "VIL-123".into(),
            url: "https://linear.app/issue/VIL-123".into(),
            imported: false,
        });
        let mut app = test_app(vec![issue]);
        assert_eq!(searched(&mut app, Column::Todo, "VIL").len(), 1);
        assert_eq!(searched(&mut app, Column::Todo, "vil").len(), 1);
    }

    #[test]
    fn search_skips_none_linear_identifier() {
        let issue = test_issue_titled("bork-1", "Some feature", Column::Todo);
        assert!(issue.linear_links.is_empty());
        let mut app = test_app(vec![issue]);
        let results = searched(&mut app, Column::Todo, "vil");
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn search_matches_branch_name() {
        let mut issue = test_issue_titled("bork-5", "Dark mode", Column::Todo);
        issue.worktree = Some("bork-5-dark-mode".to_string());
        let mut app = test_app(vec![issue]);
        app.project_mut().live.worktree_branches.insert(
            "bork-5-dark-mode".to_string(),
            "bork-5/dark-mode".to_string(),
        );
        let results = searched(&mut app, Column::Todo, "dark-mode");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1.id, "bork-5");
    }

    #[test]
    fn search_matches_partial_branch_name() {
        let mut issue = test_issue_titled("bork-5", "Add feature", Column::Todo);
        issue.worktree = Some("bork-5-feat".to_string());
        let mut app = test_app(vec![issue]);
        app.project_mut().live.worktree_branches.insert(
            "bork-5-feat".to_string(),
            "bork-5/feature-dark-mode".to_string(),
        );
        let results = searched(&mut app, Column::Todo, "feat");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_matches_pr_title() {
        let mut issue = test_issue_titled("bork-1", "Some task", Column::InProgress);
        issue.worktree = Some("bork-1-task".to_string());
        let mut app = test_app(vec![issue]);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1-task".to_string(), "bork-1/task".to_string());
        app.project_mut()
            .live
            .pr_statuses
            .insert("bork-1/task".to_string(), test_pr(42, "bork-1/task"));
        // PR title from test_pr is "PR #42", search for it
        let results = searched(&mut app, Column::InProgress, "PR #42");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_matches_partial_pr_title() {
        let mut issue = test_issue_titled("bork-1", "Some task", Column::InProgress);
        issue.worktree = Some("bork-1-wt".to_string());
        issue.github_pr_links.push(crate::types::LinkedGithubPr {
            number: 7,
            imported: false,
            import_source: None,
        });
        let mut app = test_app(vec![issue]);
        let custom_pr = PrStatus {
            number: 7,
            title: "Refactor auth module".into(),
            url: "https://github.com/test/repo/pull/7".into(),
            author: "testuser".into(),
            state: PrState::Open,
            is_draft: false,
            checks: None,
            review: None,
            additions: 0,
            deletions: 0,
            head_branch: "bork-1/task".into(),
            is_cross_repository: false,
            merge_blocker: None,
            merge_queue: None,
            unresolved_threads: 0,
            unresolved_threads_by_you: 0,
            updated_at: String::new(),
        };
        app.project_mut()
            .live
            .pr_statuses
            .insert("bork-1/task".to_string(), custom_pr);
        app.project_mut()
            .live
            .worktree_branches
            .insert("bork-1-wt".to_string(), "bork-1/task".to_string());
        let results = searched(&mut app, Column::InProgress, "refact");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_matches_across_any_field() {
        let mut issue = test_issue_titled("bork-1", "Add feature", Column::Todo);
        issue.linear_links.push(crate::types::LinkedLinear {
            id: "uuid".into(),
            identifier: "VIL-99".into(),
            url: "https://a".into(),
            imported: false,
        });
        let mut app = test_app(vec![issue]);
        let results = searched(&mut app, Column::Todo, "vil");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_no_duplicate_when_multiple_fields_match() {
        let mut issue = test_issue_titled("bork-fix", "Fix something", Column::Todo);
        issue.linear_links.push(crate::types::LinkedLinear {
            id: "uuid".into(),
            identifier: "FIX-1".into(),
            url: "https://a".into(),
            imported: false,
        });
        let mut app = test_app(vec![issue]);
        // "fix" matches both title, id, and linear_identifier
        let results = searched(&mut app, Column::Todo, "fix");
        assert_eq!(results.len(), 1, "issue should appear exactly once");
    }

    // ================================================================
    // Search: global search across swimlanes
    // ================================================================

    #[test]
    fn search_filters_all_visible_swimlanes() {
        let mut app = App::new(
            test_config_named("alpha"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![
                    test_issue_titled("alpha-1", "Fix login", Column::Todo),
                    test_issue_titled("alpha-2", "Add feature", Column::Todo),
                ],
            },
        );
        app.add_background_project(
            test_config_named("beta"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![
                    test_issue_titled("beta-1", "Fix crash", Column::Todo),
                    test_issue_titled("beta-2", "Dark mode", Column::Todo),
                ],
            },
        );
        app.enable_sidebar();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![alpha_id.clone(), beta_id.clone()];

        app.set_search_query("fix");

        let alpha = app.find_project(&alpha_id).unwrap();
        assert_eq!(alpha.issues_in_column(Column::Todo).len(), 1);

        let beta = app.find_project(&beta_id).unwrap();
        assert_eq!(beta.issues_in_column(Column::Todo).len(), 1);
    }

    #[test]
    fn every_project_gets_the_same_search() {
        let mut app = test_multi_app();
        app.set_search_query("test");

        let alpha = &app.projects[0];
        let beta = &app.projects[1];
        assert_eq!(alpha.filter.query(), "test");
        assert_eq!(beta.filter.query(), "test");

        let alpha_results = alpha.issues_in_column(Column::Todo);
        let beta_results = beta.issues_in_column(Column::Todo);

        // test_multi_app creates issues with titles like "Test issue alpha-1"
        // so "test" should match them
        assert!(!alpha_results.is_empty() || !beta_results.is_empty());
    }

    #[test]
    fn search_push_char_affects_all_swimlanes() {
        let mut app = App::new(
            test_config_named("alpha"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![
                    test_issue_titled("alpha-1", "Fix login", Column::Todo),
                    test_issue_titled("alpha-2", "Add feature", Column::Todo),
                ],
            },
        );
        app.add_background_project(
            test_config_named("beta"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![
                    test_issue_titled("beta-1", "Fix crash", Column::Todo),
                    test_issue_titled("beta-2", "Dark mode", Column::Todo),
                ],
            },
        );
        app.enable_sidebar();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![alpha_id.clone(), beta_id.clone()];

        let ctx = app.action_context();
        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        app.search_push_char('x', &ctx);

        let alpha = app.find_project(&alpha_id).unwrap();
        assert_eq!(alpha.issues_in_column(Column::Todo).len(), 1);

        let beta = app.find_project(&beta_id).unwrap();
        assert_eq!(beta.issues_in_column(Column::Todo).len(), 1);
    }

    #[test]
    fn search_cancel_clears_across_swimlanes() {
        let mut app = App::new(
            test_config_named("alpha"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![
                    test_issue_titled("alpha-1", "Fix login", Column::Todo),
                    test_issue_titled("alpha-2", "Add feature", Column::Todo),
                ],
            },
        );
        app.add_background_project(
            test_config_named("beta"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![test_issue_titled("beta-1", "Fix crash", Column::Todo)],
            },
        );
        app.enable_sidebar();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![alpha_id.clone(), beta_id.clone()];

        let ctx = app.action_context();
        app.start_search();
        app.search_push_char('f', &ctx);
        app.search_push_char('i', &ctx);
        app.search_push_char('x', &ctx);
        app.cancel_search();

        assert!(app.search_query().is_empty());
        let alpha = app.find_project(&alpha_id).unwrap();
        assert_eq!(alpha.issues_in_column(Column::Todo).len(), 2);
        let beta = app.find_project(&beta_id).unwrap();
        assert_eq!(beta.issues_in_column(Column::Todo).len(), 1);
    }

    #[test]
    fn search_clear_clears_across_swimlanes() {
        let mut app = App::new(
            test_config_named("alpha"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![
                    test_issue_titled("alpha-1", "Fix login", Column::Todo),
                    test_issue_titled("alpha-2", "Add feature", Column::Todo),
                ],
            },
        );
        app.add_background_project(
            test_config_named("beta"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![test_issue_titled("beta-1", "Fix crash", Column::Todo)],
            },
        );
        app.enable_sidebar();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![alpha_id.clone(), beta_id.clone()];

        app.set_search_query("fix");
        let ctx = app.action_context();
        app.clear_search(&ctx);

        assert!(app.search_query().is_empty());
        let alpha = app.find_project(&alpha_id).unwrap();
        assert_eq!(alpha.issues_in_column(Column::Todo).len(), 2);
        let beta = app.find_project(&beta_id).unwrap();
        assert_eq!(beta.issues_in_column(Column::Todo).len(), 1);
    }

    // ================================================================
    // Search: navigation with active search query
    // ================================================================

    #[test]
    fn move_selection_down_respects_search_filter() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-2", "Add feature", Column::Todo),
            test_issue_titled("bork-3", "Fix crash", Column::Todo),
        ]);
        app.project_mut().cursor.column = Column::Todo;
        app.project_mut().cursor.rows[0] = 0;
        app.set_search_query("fix");
        app.project_mut().clamp_all_rows();

        // Only 2 "fix" results, move down once
        app.project_mut().move_selection_down();
        assert_eq!(app.project().cursor.rows[0], 1);

        // Moving down again should not go past the filtered count
        app.project_mut().move_selection_down();
        assert_eq!(app.project().cursor.rows[0], 1);
    }

    #[test]
    fn scroll_to_bottom_respects_search_filter() {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-2", "Add feature", Column::Todo),
            test_issue_titled("bork-3", "Fix crash", Column::Todo),
        ]);
        app.project_mut().cursor.column = Column::Todo;
        app.set_search_query("fix");
        app.project_mut().scroll_to_bottom();
        assert_eq!(
            app.project().cursor.rows[0],
            1,
            "should scroll to last filtered item (index 1 of 2 fix results)"
        );
    }

    /// Three cards in To Do, of which the first and last match "fix", with
    /// the search on and the cursor on the last match.
    fn app_searching_fix_on_the_last_match() -> App {
        let mut app = test_app(vec![
            test_issue_titled("bork-1", "Fix login", Column::Todo),
            test_issue_titled("bork-2", "Add feature", Column::Todo),
            test_issue_titled("bork-3", "Fix crash", Column::Todo),
        ]);
        app.set_search_query("fix");
        app.project_mut().cursor.place(Column::Todo, 1);
        app
    }

    fn shown_ids(project: &Project, column: Column) -> Vec<&str> {
        project
            .issues_in_column(column)
            .iter()
            .map(|(_, issue)| issue.id.as_str())
            .collect()
    }

    fn selected_id(app: &App) -> Option<&str> {
        app.project().selected_issue().map(|i| i.id.as_str())
    }

    #[test]
    fn moving_a_card_under_a_search_moves_the_one_under_the_cursor() {
        let mut app = app_searching_fix_on_the_last_match();
        assert_eq!(selected_id(&app), Some("bork-3"));

        assert_eq!(app.project_mut().move_issue_right(), 1);

        let project = app.project();
        assert_eq!(shown_ids(project, Column::Todo), ["bork-1"]);
        assert_eq!(shown_ids(project, Column::InProgress), ["bork-3"]);
        assert_eq!(project.issues[1].column, Column::Todo, "hidden card stays");
    }

    #[test]
    fn reordering_under_a_search_swaps_with_the_shown_neighbour() {
        let mut app = app_searching_fix_on_the_last_match();

        app.project_mut().move_issue_up();

        assert_eq!(shown_ids(app.project(), Column::Todo), ["bork-3", "bork-1"]);
        assert_eq!(selected_id(&app), Some("bork-3"));
    }

    #[test]
    fn marking_under_a_search_marks_the_card_under_the_cursor() {
        let mut app = app_searching_fix_on_the_last_match();

        app.project_mut().toggle_mark();

        let marked: Vec<&String> = app.project().marked_issues.iter().collect();
        assert_eq!(marked, ["bork-3"]);
    }

    #[test]
    fn a_new_card_that_matches_the_search_gets_the_cursor() {
        let mut app = app_searching_fix_on_the_last_match();

        app.project_mut()
            .add_issue(test_issue_titled("bork-4", "Fix typo", Column::Todo));

        assert_eq!(selected_id(&app), Some("bork-4"));
    }

    #[test]
    fn a_new_card_the_search_hides_leaves_the_cursor_on_a_shown_card() {
        let mut app = app_searching_fix_on_the_last_match();

        app.project_mut()
            .add_issue(test_issue_titled("bork-4", "Add docs", Column::Todo));

        assert_eq!(selected_id(&app), Some("bork-3"));
    }

    #[test]
    fn a_new_card_the_search_hides_is_selected_once_the_search_is_cleared() {
        let mut app = test_app(vec![test_issue_titled(
            "bork-1",
            "Fix login",
            Column::InProgress,
        )]);
        app.set_search_query("fix");
        app.project_mut().cursor.place(Column::InProgress, 0);

        app.project_mut()
            .add_issue(test_issue_titled("bork-2", "Add docs", Column::Todo));
        assert_eq!(selected_id(&app), None);

        let ctx = app.action_context();
        app.clear_search(&ctx);
        assert_eq!(selected_id(&app), Some("bork-2"));
    }

    #[test]
    fn an_outside_change_keeps_the_cursor_on_a_card_the_search_shows() {
        let mut app = app_searching_fix_on_the_last_match();
        let mut file_state = app.project().to_state();
        file_state.issues.retain(|issue| issue.id != "bork-3");

        app.project_mut().merge_external_state(file_state);

        assert_eq!(shown_ids(app.project(), Column::Todo), ["bork-1"]);
        assert_eq!(selected_id(&app), Some("bork-1"));
    }

    #[test]
    fn a_project_added_during_a_search_is_searched_too() {
        let mut app = test_app(vec![]);
        app.set_search_query("fix");

        app.add_background_project(
            test_config_named("beta"),
            AppState {
                issues: vec![
                    test_issue_titled("beta-1", "Fix crash", Column::Todo),
                    test_issue_titled("beta-2", "Dark mode", Column::Todo),
                ],
                ..AppState::default()
            },
        );

        assert_eq!(shown_ids(&app.projects[1], Column::Todo), ["beta-1"]);
    }

    #[test]
    fn search_and_the_other_filters_narrow_the_board_together() {
        let mut linked = linked_issue("bork-1", &["bork-2"]);
        linked.title = "Fix login".into();
        let mut other = linked_issue("bork-2", &["bork-1"]);
        other.title = "Add feature".into();
        let mut app = test_app(vec![
            linked,
            other,
            test_issue_titled("bork-3", "Fix crash", Column::Todo),
        ]);

        app.project_mut().filter.linked_to = Some("bork-1".into());
        assert_eq!(shown_ids(app.project(), Column::Todo), ["bork-1", "bork-2"]);

        app.set_search_query("fix");
        assert_eq!(shown_ids(app.project(), Column::Todo), ["bork-1"]);
    }

    #[test]
    fn search_matches_pr_and_stack_numbers() {
        let mut with_pr = test_issue_titled("bork-1", "Some task", Column::Todo);
        with_pr.github_pr_links.push(crate::types::LinkedGithubPr {
            number: 412,
            imported: false,
            import_source: None,
        });
        let mut with_stack = test_issue_titled("bork-2", "Other task", Column::Todo);
        with_stack.github_stack = Some(77);
        let mut app = test_app(vec![with_pr, with_stack]);

        for (query, expected) in [
            ("#412", vec!["bork-1"]),
            ("412", vec!["bork-1"]),
            ("stack #77", vec!["bork-2"]),
            ("STACK #77", vec!["bork-2"]),
            ("#9", vec![]),
        ] {
            app.set_search_query(query);
            assert_eq!(shown_ids(app.project(), Column::Todo), expected, "{query}");
        }
    }

    // ================================================================
    // Linear picker
    // ================================================================

    /// A board whose only card was imported from the Linear ticket `lin-1`
    /// while the ticket was titled "Fix login", with that poll applied.
    fn board_with_card_imported_from_linear() -> App {
        let mut issue = test_issue_titled("bork-1", "Fix login", Column::Todo);
        issue.linear_links.push(LinkedLinear {
            id: "lin-1".into(),
            identifier: "TEST-1".into(),
            url: String::new(),
            imported: true,
        });
        let mut app = test_app(vec![issue]);
        linear_poll_finds_title(&mut app, "Fix login", &[]);
        app.project_mut().mark_saved();
        app
    }

    /// A Linear poll in which ticket `lin-1` is titled `title`. Returns
    /// whether a card changed.
    fn linear_poll_finds_title(app: &mut App, title: &str, protected: &[&str]) -> bool {
        let result = LinearPollResult {
            issues: vec![test_linear_issue("lin-1", "TEST-1", title)],
            projects: Vec::new(),
            error: None,
        };
        let protected = protected.iter().map(|id| id.to_string()).collect();
        app.project_mut().apply_linear_poll(&result, &protected)
    }

    #[test]
    fn linear_card_takes_the_new_title_of_its_ticket() {
        let mut app = board_with_card_imported_from_linear();

        assert!(linear_poll_finds_title(
            &mut app,
            "Fix the login redirect",
            &[]
        ));

        assert_eq!(app.project().issues[0].title, "Fix the login redirect");
        assert!(app.project().is_dirty());
    }

    #[test]
    fn linear_poll_with_nothing_renamed_leaves_the_board_clean() {
        let mut app = board_with_card_imported_from_linear();

        assert!(!linear_poll_finds_title(&mut app, "Fix login", &[]));

        assert_eq!(app.project().issues[0].title, "Fix login");
        assert!(!app.project().is_dirty());
    }

    #[test]
    fn linear_card_with_a_hand_edited_title_keeps_it_across_polls() {
        let mut app = board_with_card_imported_from_linear();
        app.project_mut().issues[0].title = "Login bug (mine)".into();

        assert!(!linear_poll_finds_title(&mut app, "Fix login", &[]));
        assert!(!linear_poll_finds_title(
            &mut app,
            "Fix the login redirect",
            &[]
        ));
        assert!(!linear_poll_finds_title(
            &mut app,
            "Fix the login redirect",
            &[]
        ));

        assert_eq!(app.project().issues[0].title, "Login bug (mine)");
        assert!(!app.project().is_dirty());
    }

    #[test]
    fn linear_card_follows_a_rename_made_while_bork_was_not_running() {
        let app = board_with_card_imported_from_linear();
        let saved = serde_json::to_string(&app.project().issues).unwrap();
        let mut restarted = test_app(serde_json::from_str(&saved).unwrap());

        assert!(linear_poll_finds_title(
            &mut restarted,
            "Fix the login redirect",
            &[]
        ));

        assert_eq!(
            restarted.project().issues[0].title,
            "Fix the login redirect"
        );
    }

    #[test]
    fn linear_card_saved_before_titles_were_recorded_keeps_an_edited_title() {
        let mut app = board_with_card_imported_from_linear();
        let issue = &mut app.project_mut().issues[0];
        issue.linear_title = None;
        issue.title = "Login bug (mine)".into();
        let saved = serde_json::to_string(&app.project().issues).unwrap();
        let mut restarted = test_app(serde_json::from_str(&saved).unwrap());

        assert!(!linear_poll_finds_title(&mut restarted, "Fix login", &[]));

        assert_eq!(restarted.project().issues[0].title, "Login bug (mine)");
    }

    #[test]
    fn linear_card_open_in_the_edit_dialog_is_not_retitled_under_it() {
        let mut app = board_with_card_imported_from_linear();

        assert!(!linear_poll_finds_title(
            &mut app,
            "Fix the login redirect",
            &["bork-1"]
        ));
        assert_eq!(app.project().issues[0].title, "Fix login");

        // The dialog saved the title unchanged, so the next poll catches up.
        assert!(linear_poll_finds_title(
            &mut app,
            "Fix the login redirect",
            &[]
        ));
        assert_eq!(app.project().issues[0].title, "Fix the login redirect");
    }

    #[test]
    fn card_with_an_attached_linear_ticket_keeps_its_title() {
        let mut app = board_with_card_imported_from_linear();
        app.project_mut().issues[0].linear_links[0].imported = false;
        app.project_mut().issues[0].linear_title = None;

        assert!(!linear_poll_finds_title(
            &mut app,
            "Fix the login redirect",
            &[]
        ));

        assert_eq!(app.project().issues[0].title, "Fix login");
    }

    #[test]
    fn orchestrator_imported_from_a_linear_project_follows_its_name() {
        let mut issue = test_issue_titled("bork-1", "Billing revamp", Column::Todo);
        issue.kind = IssueKind::Orchestrator;
        issue
            .linear_projects
            .push(crate::types::LinkedLinearProject {
                id: "proj-1".into(),
                slug: "abc123".into(),
                name: "Billing revamp".into(),
                url: String::new(),
                imported: true,
            });
        let mut app = test_app(vec![issue]);
        let poll_naming_project = |name: &str| LinearPollResult {
            issues: Vec::new(),
            projects: vec![LinearProject {
                id: "proj-1".into(),
                slug: "abc123".into(),
                name: name.into(),
                url: String::new(),
                status_name: "Started".into(),
            }],
            error: None,
        };
        let project = app.project_mut();
        project.apply_linear_poll(&poll_naming_project("Billing revamp"), &HashSet::new());

        assert!(project.apply_linear_poll(&poll_naming_project("Billing v2"), &HashSet::new()));

        assert_eq!(project.issues[0].title, "Billing v2");
    }

    #[test]
    fn a_project_added_after_the_tool_check_still_offers_linear() {
        let mut app = test_app(vec![]);
        app.tools.linear = true;
        app.add_background_project(test_config_named("later"), AppState::default());
        app.focused_project = app.projects[1].id();

        let ctx = app.action_context();
        app.open_dialog(&ctx);

        assert!(app.dialog().unwrap().linear_available);
    }

    #[test]
    fn open_linear_picker_requires_issues() {
        let mut app = test_app(vec![]);
        app.tools.linear = true;
        app.project_mut().live.linear_issues = vec![];

        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert!(app.import_picker().is_none());
    }

    #[test]
    fn open_linear_picker_with_issues() {
        let mut app = test_app(vec![]);
        app.tools.linear = true;
        app.project_mut().live.linear_issues =
            vec![test_linear_issue("uuid-1", "TEST-1", "First issue")];

        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        assert_eq!(app.input_mode(), InputMode::LinearPicker);
        assert!(app.import_picker().is_some());
    }

    #[test]
    fn close_linear_picker_restores_normal_mode() {
        let mut app = test_app(vec![]);
        app.tools.linear = true;
        app.project_mut().live.linear_issues =
            vec![test_linear_issue("uuid-1", "TEST-1", "First issue")];

        let ctx = app.action_context();
        app.open_import_picker(&ctx);
        app.close_overlay();
        assert_eq!(app.input_mode(), InputMode::Normal);
        assert!(app.import_picker().is_none());
    }

    #[test]
    fn filtered_linear_issues_includes_already_imported() {
        let mut issue = test_issue("test-1", Column::Todo);
        issue.linear_links.push(crate::types::LinkedLinear {
            id: "uuid-1".into(),
            identifier: "TEST-1".into(),
            url: "https://a".into(),
            imported: true,
        });
        let mut app = test_app(vec![issue]);

        app.project_mut().live.linear_issues = vec![
            test_linear_issue("uuid-1", "TEST-1", "Already imported"),
            test_linear_issue("uuid-2", "TEST-2", "Not imported"),
        ];
        let ctx = app.action_context();
        app.open_import_picker(&ctx);

        let filtered = app.filtered_linear_issues();
        assert_eq!(filtered.len(), 2);
    }

    #[test]
    fn filtered_linear_issues_filters_by_search() {
        let mut app = test_app(vec![]);
        app.project_mut().live.linear_issues = vec![
            test_linear_issue("uuid-1", "TEST-1", "Add login page"),
            test_linear_issue("uuid-2", "TEST-2", "Fix dashboard bug"),
            test_linear_issue("uuid-3", "TEST-3", "Add logout button"),
        ];
        let ctx = app.action_context();
        app.open_import_picker(&ctx);

        if let Some(picker) = app.import_picker_mut() {
            picker.search = "add".to_string();
        }

        let filtered = app.filtered_linear_issues();
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].identifier, "TEST-1");
        assert_eq!(filtered[1].identifier, "TEST-3");
    }

    #[test]
    fn filtered_linear_issues_matches_identifier() {
        let mut app = test_app(vec![]);
        app.project_mut().live.linear_issues = vec![
            test_linear_issue("uuid-1", "TEST-1", "First"),
            test_linear_issue("uuid-2", "DOC-99", "Second"),
        ];
        let ctx = app.action_context();
        app.open_import_picker(&ctx);

        if let Some(picker) = app.import_picker_mut() {
            picker.search = "doc".to_string();
        }

        let filtered = app.filtered_linear_issues();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].identifier, "DOC-99");
    }

    // --- Multi-project tests ---

    fn test_multi_app() -> App {
        let mut app = App::new(
            test_config_named("alpha"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![test_issue("alpha-1", Column::Todo)],
            },
        );
        app.add_background_project(
            test_config_named("beta"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![
                    test_issue("beta-1", Column::Todo),
                    test_issue("beta-2", Column::InProgress),
                ],
            },
        );
        app.add_background_project(
            test_config_named("gamma"),
            AppState {
                last_prune_at: None,
                deleted_issues: Vec::new(),
                issues: vec![test_issue("gamma-1", Column::CodeReview)],
            },
        );
        app.enable_sidebar();
        app
    }

    #[test]
    fn visible_swimlanes_default_single() {
        let app = test_multi_app();
        let lanes = app.visible_swimlanes();
        assert_eq!(lanes, vec![app.projects[0].id()]);
    }

    #[test]
    fn visible_swimlanes_with_ids() {
        let mut app = test_multi_app();
        let ids: Vec<ProjectId> = vec![app.projects[0].id(), app.projects[1].id()];
        app.sidebar.as_mut().unwrap().swimlanes = ids.clone();
        let lanes = app.visible_swimlanes();
        assert_eq!(lanes, ids);
    }

    #[test]
    fn visible_swimlanes_filters_invalid() {
        let mut app = test_multi_app();
        let valid_id = app.projects[0].id();
        let bogus_id = PathBuf::from("/tmp/nonexistent");
        app.sidebar.as_mut().unwrap().swimlanes = vec![valid_id.clone(), bogus_id];
        let lanes = app.visible_swimlanes();
        assert_eq!(lanes, vec![valid_id]);
    }

    #[test]
    fn visible_swimlane_count_matches_vec() {
        let mut app = test_multi_app();
        assert_eq!(app.visible_swimlane_count(), app.visible_swimlanes().len());
        app.sidebar.as_mut().unwrap().swimlanes = vec![app.projects[0].id(), app.projects[2].id()];
        assert_eq!(app.visible_swimlane_count(), app.visible_swimlanes().len());
        app.sidebar.as_mut().unwrap().swimlanes = vec![
            app.projects[0].id(),
            app.projects[1].id(),
            app.projects[2].id(),
        ];
        assert_eq!(app.visible_swimlane_count(), app.visible_swimlanes().len());
    }

    #[test]
    fn active_project_id_default() {
        let app = test_multi_app();
        assert_eq!(app.active_project_id(), app.projects[0].id());
        assert_eq!(app.active_project().config.project_name, "alpha");
    }

    #[test]
    fn active_project_id_with_swimlanes() {
        let mut app = test_multi_app();
        app.sidebar.as_mut().unwrap().swimlanes = vec![
            app.projects[0].id(),
            app.projects[1].id(),
            app.projects[2].id(),
        ];
        app.focused_swimlane = 0;
        assert_eq!(app.active_project_id(), app.projects[0].id());
        app.focused_swimlane = 1;
        assert_eq!(app.active_project_id(), app.projects[1].id());
        assert_eq!(app.active_project().config.project_name, "beta");
        app.focused_swimlane = 2;
        assert_eq!(app.active_project_id(), app.projects[2].id());
        assert_eq!(app.active_project().config.project_name, "gamma");
    }

    #[test]
    fn active_project_id_out_of_range_fallback() {
        let mut app = test_multi_app();
        app.sidebar.as_mut().unwrap().swimlanes = vec![app.projects[0].id()];
        app.focused_swimlane = 5;
        assert_eq!(app.active_project_id(), app.focused_project);
    }

    #[test]
    fn card_size_by_swimlane_count() {
        let mut app = test_multi_app();
        assert_eq!(app.card_size(), CardSize::Full);

        app.sidebar.as_mut().unwrap().swimlanes = vec![app.projects[0].id(), app.projects[1].id()];
        assert_eq!(app.card_size(), CardSize::Full);

        app.sidebar.as_mut().unwrap().swimlanes = vec![
            app.projects[0].id(),
            app.projects[1].id(),
            app.projects[2].id(),
        ];
        assert_eq!(app.card_size(), CardSize::Medium);
    }

    #[test]
    fn add_background_project() {
        let mut app = test_app(vec![test_issue("a-1", Column::Todo)]);
        assert_eq!(app.projects.len(), 1);
        app.add_background_project(test_config_named("other"), AppState::default());
        assert_eq!(app.projects.len(), 2);
        assert_eq!(app.projects[1].config.project_name, "other");
    }

    #[test]
    fn enable_sidebar_needs_two_projects() {
        let mut app = test_app(vec![]);
        app.enable_sidebar();
        assert!(app.sidebar.is_none());

        app.add_background_project(test_config_named("b"), AppState::default());
        app.enable_sidebar();
        assert!(app.sidebar.is_some());
    }

    #[test]
    fn project_switch_updates_focused() {
        let mut app = test_multi_app();
        assert_eq!(app.focused_project, app.projects[0].id());
        app.focused_project = app.projects[2].id();
        assert_eq!(app.project().config.project_name, "gamma");
    }

    // --- High-impact multi-project tests ---

    #[test]
    fn action_context_survives_swimlane_switch() {
        let mut app = test_multi_app();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().swimlanes =
            vec![app.projects[0].id(), beta_id.clone(), app.projects[2].id()];
        app.focused_swimlane = 1;

        let ctx = app.action_context();
        assert_eq!(ctx.project_id, beta_id);

        app.focused_swimlane = 0;
        assert_eq!(
            ctx.project_id, beta_id,
            "context should still point to beta after swimlane switch"
        );

        let resolved = app.context_project(&ctx);
        assert_eq!(resolved.config.project_name, "beta");
    }

    #[test]
    fn find_project_with_unknown_id_returns_none() {
        let app = test_multi_app();
        let bogus = PathBuf::from("/nonexistent/path");
        assert!(app.find_project(&bogus).is_none());
    }

    #[test]
    fn focused_project_id_stable_after_adding_projects() {
        let mut app = test_multi_app();
        let original_focused = app.focused_project.clone();

        app.add_background_project(test_config_named("delta"), AppState::default());

        assert_eq!(app.focused_project, original_focused);
        assert_eq!(app.project().config.project_name, "alpha");
    }

    #[test]
    fn visible_swimlanes_filters_bogus_ids() {
        let mut app = test_multi_app();
        let bogus = PathBuf::from("/nonexistent/path");
        app.sidebar.as_mut().unwrap().swimlanes =
            vec![app.projects[0].id(), bogus, app.projects[1].id()];

        let lanes = app.visible_swimlanes();
        assert_eq!(lanes.len(), 2);
        assert_eq!(lanes[0], app.projects[0].id());
        assert_eq!(lanes[1], app.projects[1].id());
    }

    #[test]
    fn swimlane_toggle_roundtrip() {
        let mut app = test_multi_app();
        let beta_id = app.projects[1].id();

        assert_eq!(app.sidebar.as_ref().unwrap().swimlanes.len(), 1);

        app.sidebar
            .as_mut()
            .unwrap()
            .swimlanes
            .push(beta_id.clone());
        assert_eq!(app.visible_swimlane_count(), 2);

        let pos = app
            .sidebar
            .as_ref()
            .unwrap()
            .swimlanes
            .iter()
            .position(|id| *id == beta_id)
            .unwrap();
        app.sidebar.as_mut().unwrap().swimlanes.remove(pos);
        assert_eq!(app.visible_swimlane_count(), 1);

        app.sidebar
            .as_mut()
            .unwrap()
            .swimlanes
            .push(beta_id.clone());
        assert_eq!(app.visible_swimlane_count(), 2);
        assert!(app.find_project(&beta_id).is_some());
    }

    #[test]
    fn search_is_global_on_app() {
        let mut app = test_multi_app();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![alpha_id.clone(), beta_id.clone()];

        app.focused_swimlane = 0;
        let ctx = app.action_context();
        app.search_push_char('x', &ctx);
        assert_eq!(app.search_query(), "x");

        app.focused_swimlane = 1;
        let ctx = app.action_context();
        app.search_push_char('y', &ctx);
        assert_eq!(app.search_query(), "xy");
    }

    #[test]
    fn context_project_mut_falls_back_to_focused() {
        let mut app = test_multi_app();
        let bogus_ctx = ActionContext {
            project_id: PathBuf::from("/nonexistent"),
        };
        let project = app.context_project_mut(&bogus_ctx);
        assert_eq!(project.config.project_name, "alpha");
    }

    // --- apply_reload_result tests ---

    fn registry_entry(label: &str, project: &str) -> crate::global_config::ProjectEntry {
        crate::global_config::ProjectEntry {
            name: project.into(),
            path: PathBuf::from(format!("/tmp/test-{}", project)),
            label: Some(label.into()),
        }
    }

    #[test]
    fn sync_with_registry_applies_names_and_order() {
        let mut app = test_multi_app();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().selected = 1;

        app.sync_with_registry(&[
            registry_entry("Gamma!", "gamma"),
            registry_entry("Beta!", "beta"),
        ]);

        let names: Vec<&str> = app.projects.iter().map(|p| p.display_name()).collect();
        // alpha is missing from the registry, so it shows its config name and goes last.
        assert_eq!(names, ["Gamma!", "Beta!", "alpha"]);
        assert_eq!(app.sidebar_selected_id(), Some(beta_id));
    }

    #[test]
    fn move_sidebar_project_swaps_and_stops_at_edges() {
        let mut app = test_multi_app();
        let alpha_id = app.projects[0].id();

        assert!(app.move_sidebar_project(true).is_none());
        let order = app.move_sidebar_project(false).unwrap();
        assert_eq!(order[1], alpha_id);
        assert_eq!(app.sidebar_selected_id(), Some(alpha_id.clone()));

        app.move_sidebar_project(false).unwrap();
        assert!(app.move_sidebar_project(false).is_none());
        assert_eq!(app.projects[2].id(), alpha_id);
    }

    #[test]
    fn removing_selected_project_keeps_cursor_row() {
        let mut app = test_multi_app();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().selected = 1;

        app.remove_projects(&[beta_id]);

        assert_eq!(app.projects.len(), 2);
        assert_eq!(app.sidebar.as_ref().unwrap().selected, 1);
    }

    #[test]
    fn apply_reload_adds_new_projects() {
        let mut app = test_app(vec![]);
        assert_eq!(app.projects.len(), 1);
        assert!(app.sidebar.is_none());

        let result = crate::global_config::ReloadResult {
            new_projects: vec![(test_config_named("beta"), AppState::default())],
            ..Default::default()
        };
        app.apply_reload_result(result, &[]);

        assert_eq!(app.projects.len(), 2);
        assert_eq!(app.projects[1].config.project_name, "beta");
        assert!(app.sidebar.is_some());
    }

    #[test]
    fn apply_reload_empty_is_noop() {
        let mut app = test_app(vec![]);
        let result = crate::global_config::ReloadResult::default();
        app.apply_reload_result(result, &[]);

        assert_eq!(app.projects.len(), 1);
        assert!(app.sidebar.is_none());
    }

    #[test]
    fn apply_reload_preserves_existing_sidebar_state() {
        let mut app = test_multi_app();
        let beta_id = app.projects[1].id();
        app.sidebar.as_mut().unwrap().swimlanes = vec![app.projects[0].id(), beta_id.clone()];
        app.sidebar.as_mut().unwrap().selected = 1;

        let result = crate::global_config::ReloadResult::default();
        app.apply_reload_result(result, &[]);

        let sidebar = app.sidebar.as_ref().unwrap();
        assert_eq!(sidebar.swimlanes.len(), 2);
        assert!(sidebar.swimlanes.contains(&beta_id));
        assert_eq!(sidebar.selected, 1);
    }

    #[test]
    fn apply_reload_enables_sidebar_on_second_project() {
        let mut app = test_app(vec![]);
        assert!(app.sidebar.is_none());

        let result = crate::global_config::ReloadResult {
            new_projects: vec![
                (test_config_named("beta"), AppState::default()),
                (test_config_named("gamma"), AppState::default()),
            ],
            ..Default::default()
        };
        app.apply_reload_result(result, &[]);

        assert_eq!(app.projects.len(), 3);
        assert!(app.sidebar.is_some());
    }

    #[test]
    fn apply_reload_multiple_batches_accumulate() {
        let mut app = test_app(vec![]);

        let result1 = crate::global_config::ReloadResult {
            new_projects: vec![(test_config_named("beta"), AppState::default())],
            ..Default::default()
        };
        app.apply_reload_result(result1, &[]);
        assert_eq!(app.projects.len(), 2);

        let result2 = crate::global_config::ReloadResult {
            new_projects: vec![(test_config_named("gamma"), AppState::default())],
            ..Default::default()
        };
        app.apply_reload_result(result2, &[]);
        assert_eq!(app.projects.len(), 3);
        assert_eq!(app.projects[2].config.project_name, "gamma");
    }

    #[test]
    fn apply_reload_removes_unregistered_projects() {
        let mut app = test_multi_app();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        let sidebar = app.sidebar.as_mut().unwrap();
        sidebar.swimlanes = vec![alpha_id.clone(), beta_id.clone()];
        sidebar.selected = 2;
        app.focused_swimlane = 1;

        let result = crate::global_config::ReloadResult {
            new_projects: vec![],
            removed_projects: vec![beta_id.clone()],
        };
        app.apply_reload_result(result, &[]);

        assert_eq!(app.projects.len(), 2);
        assert!(app.find_project(&beta_id).is_none());
        let sidebar = app.sidebar.as_ref().unwrap();
        assert_eq!(sidebar.swimlanes, vec![alpha_id]);
        assert_eq!(sidebar.selected, 1);
        assert_eq!(app.focused_swimlane, 0);
    }

    #[test]
    fn apply_reload_keeps_selection_on_same_project() {
        let mut app = test_multi_app();
        let alpha_id = app.projects[0].id();
        let beta_id = app.projects[1].id();
        let gamma_id = app.projects[2].id();
        app.focused_project = gamma_id.clone();
        let sidebar = app.sidebar.as_mut().unwrap();
        sidebar.swimlanes = vec![alpha_id.clone(), beta_id.clone(), gamma_id.clone()];
        sidebar.selected = 1;
        app.focused_swimlane = 1;

        let result = crate::global_config::ReloadResult {
            removed_projects: vec![alpha_id],
            ..Default::default()
        };
        app.apply_reload_result(result, &[]);

        assert_eq!(app.sidebar.as_ref().unwrap().selected, 0);
        assert_eq!(app.focused_swimlane, 0);
        assert_eq!(app.active_project_id(), beta_id);
    }

    #[test]
    fn apply_reload_keeps_focused_project() {
        let mut app = test_multi_app();
        let alpha_id = app.focused_project.clone();

        let result = crate::global_config::ReloadResult {
            new_projects: vec![],
            removed_projects: vec![alpha_id.clone()],
        };
        app.apply_reload_result(result, &[]);

        assert_eq!(app.projects.len(), 3);
        assert!(app.find_project(&alpha_id).is_some());
    }

    // ---------------------------------------------------------------
    // merge_issue_fields (3-way per-field merge)
    // ---------------------------------------------------------------

    #[test]
    fn merge_field_file_changed_memory_unchanged() {
        let base = test_issue_titled("a", "Original", Column::Todo);
        let mut memory = base.clone();
        let mut file = base.clone();
        file.title = "Updated externally".to_string();

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.title, "Updated externally");
    }

    #[test]
    fn merge_field_memory_changed_file_unchanged() {
        let base = test_issue_titled("a", "Original", Column::Todo);
        let mut memory = base.clone();
        memory.title = "Updated locally".to_string();
        let file = base.clone();

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.title, "Updated locally");
    }

    #[test]
    fn merge_field_both_changed_memory_wins() {
        let base = test_issue_titled("a", "Original", Column::Todo);
        let mut memory = base.clone();
        memory.title = "Local edit".to_string();
        let mut file = base.clone();
        file.title = "External edit".to_string();

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.title, "Local edit");
    }

    #[test]
    fn merge_model_from_file() {
        let base = test_issue_titled("a", "T", Column::Todo);
        let mut memory = base.clone();
        let mut file = base.clone();
        file.model = Some("sonnet".to_string());

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn merge_skips_file_model_after_memory_agent_switch() {
        let base = test_issue_titled("a", "T", Column::Todo);
        let mut memory = base.clone();
        let _ = memory.set_agent_kind(AgentKind::Codex);
        let mut file = base.clone();
        file.model = Some("sonnet".to_string());

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.agent_kind, AgentKind::Codex);
        assert_eq!(memory.model, None);
    }

    #[test]
    fn merge_field_neither_changed() {
        let base = test_issue_titled("a", "Same", Column::Todo);
        let mut memory = base.clone();
        let file = base.clone();

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.title, "Same");
    }

    #[test]
    fn merge_sessions_entrywise_keeps_both_sides() {
        let base = test_issue_titled("a", "Original", Column::Todo);
        let mut memory = base.clone();
        memory
            .sessions
            .insert(AgentKind::Claude, "uuid-local".to_string());
        let mut file = base.clone();
        file.sessions
            .insert(AgentKind::OpenCode, "ses_external".to_string());

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(
            memory.sessions.get(&AgentKind::Claude).map(String::as_str),
            Some("uuid-local"),
            "memory-side entry survives"
        );
        assert_eq!(
            memory
                .sessions
                .get(&AgentKind::OpenCode)
                .map(String::as_str),
            Some("ses_external"),
            "file-side entry merges in"
        );
    }

    #[test]
    fn merge_memory_side_conversion_adopts_a_file_session_insert() {
        // TUI converts to orchestrator while an external launch records a
        // session. The conversion keeps sessions, so the new one merges in.
        let base = test_issue_titled("a", "Original", Column::Todo);
        let mut memory = base.clone();
        let _ = memory.set_kind(IssueKind::Orchestrator, true);
        let mut file = base.clone();
        file.sessions
            .insert(AgentKind::OpenCode, "ses_external".to_string());

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.kind, IssueKind::Orchestrator);
        assert_eq!(
            memory
                .sessions
                .get(&AgentKind::OpenCode)
                .map(String::as_str),
            Some("ses_external")
        );
        assert!(memory.kind_brief_pending);
    }

    #[test]
    fn merge_pruned_at_and_setup_ran_adopt_file_changes() {
        let base = test_issue_titled("a", "Original", Column::Todo);
        let mut memory = base.clone();
        let mut file = base.clone();
        file.pruned_at = Some(1_700_000_000);
        file.setup_ran = true;

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.pruned_at, Some(1_700_000_000));
        assert!(memory.setup_ran);
    }

    #[test]
    fn merge_file_side_conversion_keeps_a_memory_session_and_the_owed_brief() {
        // The CLI converted the issue to an orchestrator while the TUI
        // recorded a session: the session stays and the brief is still owed.
        let base = test_issue_titled("a", "Original", Column::Todo);
        let mut memory = base.clone();
        memory
            .sessions
            .insert(AgentKind::OpenCode, "ses_running".to_string());
        let mut file = base.clone();
        let _ = file.set_kind(IssueKind::Orchestrator, true);

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.kind, IssueKind::Orchestrator);
        assert_eq!(
            memory
                .sessions
                .get(&AgentKind::OpenCode)
                .map(String::as_str),
            Some("ses_running")
        );
        assert!(memory.kind_brief_pending);
    }

    #[test]
    fn merge_fields_independent_per_field() {
        let base = test_issue_titled("a", "Original", Column::Todo);
        let mut memory = base.clone();
        memory.title = "Local title".to_string();
        // memory.column stays Todo (unchanged from base)

        let mut file = base.clone();
        file.column = Column::InProgress;
        // file.title stays "Original" (unchanged from base)

        merge_issue_fields(&mut memory, &base, &file);
        assert_eq!(memory.title, "Local title", "memory wins on title");
        assert_eq!(memory.column, Column::InProgress, "file wins on column");
    }

    #[test]
    fn merge_covers_every_serialized_issue_field() {
        // The compile-time destructuring guard in merge_issue_fields fails the
        // build when Issue grows a field, but a `skip_serializing` field would
        // trip that guard without needing a merge (they never persist). This
        // test pins the serialized surface so a *persisted* field addition also
        // shows up as a red test pointing back at the merge coverage.
        //
        // Legacy fields are `skip_serializing`, so they are absent here on
        // purpose. When you add a field to this set, wire it into
        // merge_issue_fields (a merge_field!() call or the sessions logic).
        let mut issue = test_issue("a", Column::Todo);
        issue.sessions.insert(AgentKind::OpenCode, "s".to_string());
        issue.pr_import_baseline = Some(PrImportBaseline {
            title: "original".into(),
            prompt: None,
            agent_kind: AgentKind::OpenCode,
            agent_mode: crate::types::AgentMode::Plan,
            number: 42,
            source: PrImportSource::Authored,
        });
        issue.stack_review_import = Some(crate::types::StackReviewImport {
            stack_number: 10,
            requested_prs: vec![42],
            generated_prompt: "review stack".into(),
        });
        issue
            .linear_projects
            .push(crate::types::LinkedLinearProject {
                id: "p".into(),
                slug: "abc123".into(),
                name: "Project".into(),
                url: String::new(),
                imported: false,
            });
        let value = serde_json::to_value(&issue).expect("issue serializes");
        let object = value.as_object().expect("issue is a JSON object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();

        let mut expected = vec![
            "id",
            "title",
            "kind",
            "column",
            "agent_kind",
            "agent_mode",
            "prompt",
            "worktree",
            "done_at",
            "sessions",
            "pruned_at",
            "setup_ran",
            "linear_links",
            "linear_projects",
            "github_pr_links",
            "pr_import_baseline",
            "stack_review_import",
            "linked_issues",
        ];
        expected.sort_unstable();

        assert_eq!(
            keys, expected,
            "serialized Issue fields changed; update merge_issue_fields coverage \
             and this list together"
        );
    }

    // ---------------------------------------------------------------
    // merge_external_state (full Project-level merge)
    // ---------------------------------------------------------------

    #[test]
    fn add_issue_selects_the_new_card_and_marks_the_state_dirty() {
        let mut project = test_project(vec![
            test_issue("a", Column::Todo),
            test_issue("b", Column::CodeReview),
        ]);

        project.add_issue(test_issue("c", Column::CodeReview));

        assert_eq!(project.issues.len(), 3);
        assert_eq!(project.cursor.column, Column::CodeReview);
        assert_eq!(project.cursor.rows[Column::CodeReview.index()], 1);
        assert_eq!(project.selected_issue().map(|i| i.id.as_str()), Some("c"));
        assert!(project.is_dirty());
    }

    #[test]
    fn add_issue_keeps_the_cursor_when_a_filter_hides_the_column() {
        let mut project = test_project(vec![test_issue("a", Column::Todo)]);
        project.filter.linked_to = Some("a".into());

        project.add_issue(test_issue("b", Column::CodeReview));

        assert_eq!(project.issues.len(), 2);
        assert_eq!(project.cursor.column, Column::Todo);
        assert!(project.is_dirty());
    }

    #[test]
    fn merge_takes_later_last_prune_at() {
        let mut project = test_project(vec![]);
        project.last_prune_at = Some(100);

        // External writer recorded a later prune.
        let file_state = AppState {
            last_prune_at: Some(200),
            deleted_issues: Vec::new(),
            issues: vec![],
        };
        project.merge_external_state(file_state);
        assert_eq!(project.last_prune_at, Some(200));

        // A file without the field never regresses the in-memory value.
        project.merge_external_state(AppState::default());
        assert_eq!(project.last_prune_at, Some(200));
    }

    #[test]
    fn merge_clean_state_replaces_entirely() {
        let mut project = test_project(vec![test_issue("a", Column::Todo)]);
        assert!(!project.is_dirty());

        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![test_issue("b", Column::InProgress)],
        };
        project.merge_external_state(file_state);

        assert_eq!(project.issues.len(), 1);
        assert_eq!(project.issues[0].id, "b");
        assert_eq!(project.issues[0].column, Column::InProgress);
    }

    #[test]
    fn merge_dirty_adds_new_external_issue() {
        let mut project = test_project(vec![test_issue("a", Column::Todo)]);
        project.mark_dirty();

        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![
                test_issue("a", Column::Todo),
                test_issue("b", Column::InProgress),
            ],
        };
        project.merge_external_state(file_state);

        assert_eq!(project.issues.len(), 2);
        let ids: Vec<&str> = project.issues.iter().map(|i| i.id.as_str()).collect();
        assert!(ids.contains(&"a"));
        assert!(ids.contains(&"b"));
    }

    #[test]
    fn merge_dirty_removes_externally_deleted_issue() {
        let mut project = test_project(vec![
            test_issue("a", Column::Todo),
            test_issue("b", Column::InProgress),
        ]);
        project.mark_dirty();

        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![test_issue("a", Column::Todo)],
        };
        project.merge_external_state(file_state);

        assert_eq!(project.issues.len(), 1);
        assert_eq!(project.issues[0].id, "a");
    }

    #[test]
    fn merge_dirty_field_level_merge_for_existing() {
        let original = test_issue_titled("a", "Original", Column::Todo);
        let mut project = test_project(vec![original.clone()]);

        // Local change: move to InProgress
        project.issues[0].column = Column::InProgress;
        project.mark_dirty();

        // External change: update title (but column still Todo in file, matching base)
        let mut file_issue = original;
        file_issue.title = "Renamed externally".to_string();
        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![file_issue],
        };
        project.merge_external_state(file_state);

        assert_eq!(
            project.issues[0].title, "Renamed externally",
            "file wins on title"
        );
        assert_eq!(
            project.issues[0].column,
            Column::InProgress,
            "memory wins on column"
        );
    }

    #[test]
    fn merge_dirty_locally_added_issue_kept() {
        let mut project = test_project(vec![test_issue("a", Column::Todo)]);

        // Locally add a new issue (not in base), e.g. created or restored by undo
        project.issues.push(test_issue("local-new", Column::Todo));
        project.mark_dirty();

        // External file still only has "a"
        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![test_issue("a", Column::Todo)],
        };
        project.merge_external_state(file_state);

        // Missing from both base and file means it was added here, not
        // deleted elsewhere, so it survives until the flush writes it.
        let ids: Vec<_> = project.issues.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["a", "local-new"]);
    }

    fn ids_and_titles(project: &Project) -> Vec<(&str, &str)> {
        project
            .issues
            .iter()
            .map(|i| (i.id.as_str(), i.title.as_str()))
            .collect()
    }

    #[test]
    fn merge_renumbers_a_new_card_whose_id_was_taken_on_disk() {
        let mut project = test_project(vec![test_issue("bork-1", Column::Todo)]);
        project
            .issues
            .push(test_issue_titled("bork-2", "Mine", Column::Todo));
        project.issues[0].add_link("bork-2");
        project.marked_issues.insert("bork-2".to_string());
        project.filter.linked_to = Some("bork-2".to_string());
        project.mark_dirty();

        // Another command created bork-2, then created and deleted bork-3.
        project.merge_external_state(AppState {
            last_prune_at: None,
            issues: vec![
                test_issue("bork-1", Column::Todo),
                test_issue_titled("bork-2", "Theirs", Column::Todo),
            ],
            deleted_issues: vec![DeletedIssue {
                issue: test_issue("bork-3", Column::Todo),
                deleted_at: 1,
            }],
        });

        assert_eq!(
            ids_and_titles(&project),
            [
                ("bork-1", "Test issue bork-1"),
                ("bork-4", "Mine"),
                ("bork-2", "Theirs")
            ]
        );
        assert_eq!(project.issues[0].linked_issues, ["bork-4"]);
        assert!(project.marked_issues.contains("bork-4"));
        assert_eq!(project.filter.linked_to.as_deref(), Some("bork-4"));
        assert_eq!(
            project.renumbered_issue,
            Some(("bork-2".to_string(), "bork-4".to_string()))
        );
    }

    #[test]
    fn merge_renumbers_a_new_card_whose_id_was_created_and_deleted_on_disk() {
        let mut project = test_project(vec![test_issue("bork-1", Column::Todo)]);
        project.issues.push(test_issue("bork-2", Column::Todo));
        project.mark_dirty();

        project.merge_external_state(AppState {
            last_prune_at: None,
            issues: vec![test_issue("bork-1", Column::Todo)],
            deleted_issues: vec![DeletedIssue {
                issue: test_issue("bork-2", Column::Todo),
                deleted_at: 1,
            }],
        });

        let ids: Vec<_> = project.issues.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["bork-1", "bork-3"]);
        assert_eq!(project.deleted_issues[0].issue.id, "bork-2");
    }

    #[test]
    fn merge_keeps_one_card_for_a_ticket_imported_on_both_sides() {
        let mut project = test_project(vec![test_issue("bork-1", Column::Todo)]);
        project
            .issues
            .push(test_issue_titled("eng-7", "Mine", Column::Todo));
        project.mark_dirty();

        project.merge_external_state(AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![
                test_issue("bork-1", Column::Todo),
                test_issue_titled("eng-7", "Theirs", Column::Todo),
            ],
        });

        assert_eq!(
            ids_and_titles(&project),
            [("bork-1", "Test issue bork-1"), ("eng-7", "Mine")]
        );
        assert_eq!(project.renumbered_issue, None);
    }

    #[test]
    fn merge_keeps_one_card_for_an_issue_restored_on_both_sides() {
        let deleted = DeletedIssue {
            issue: test_issue("bork-2", Column::Todo),
            deleted_at: 1,
        };
        let mut project = test_project(vec![test_issue("bork-1", Column::Todo)]);
        project.base_deleted_issues = vec![deleted.clone()];
        // Undo put it back here, `bork issue restore` on disk.
        project.issues.push(deleted.issue.clone());
        project.mark_dirty();

        project.merge_external_state(AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![test_issue("bork-1", Column::Todo), deleted.issue],
        });

        let ids: Vec<_> = project.issues.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["bork-1", "bork-2"]);
    }

    #[test]
    fn merge_dirty_keeps_a_local_delete_when_the_file_changed() {
        let mut project = test_project(vec![
            test_issue("a", Column::Todo),
            test_issue("b", Column::Todo),
        ]);
        let removed = project.issues.remove(0);
        project.deleted_issues.push(DeletedIssue {
            issue: removed,
            deleted_at: 100,
        });
        project.mark_dirty();

        // A CLI write since base touched "a" and added "c".
        let mut a = test_issue("a", Column::Todo);
        a.title = "Edited elsewhere".into();
        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![
                a,
                test_issue("b", Column::Todo),
                test_issue("c", Column::Todo),
            ],
        };
        project.merge_external_state(file_state);

        let ids: Vec<_> = project.issues.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["b", "c"]);
        assert_eq!(project.deleted_issues.len(), 1);
    }

    #[test]
    fn merge_deleted_issues_keeps_both_sides_changes() {
        let entry = |id: &str, at: u64| DeletedIssue {
            issue: test_issue(id, Column::Todo),
            deleted_at: at,
        };
        // Base had x and y. Memory deleted z; the file restored y and deleted w.
        let base = vec![entry("x", 1), entry("y", 2)];
        let memory = vec![entry("x", 1), entry("y", 2), entry("z", 3)];
        let file = vec![entry("x", 1), entry("w", 4)];

        let merged = merge_deleted_issues(&memory, &base, &file);
        let ids: Vec<_> = merged.iter().map(|e| e.issue.id.as_str()).collect();
        assert_eq!(ids, ["x", "z", "w"]);
    }

    #[test]
    fn merge_deleted_issues_keeps_a_link_handed_over_by_a_restore() {
        let entry = |links: &[&str]| {
            let mut issue = test_issue("b", Column::Todo);
            issue.linked_issues = links.iter().map(|id| id.to_string()).collect();
            DeletedIssue {
                issue,
                deleted_at: 7,
            }
        };
        let base = vec![entry(&[])];

        // A CLI restore of "a" handed its link to b's entry; memory is untouched.
        let merged = merge_deleted_issues(&base, &base, &[entry(&["a"])]);
        assert_eq!(merged[0].issue.linked_issues, ["a"]);

        // Both sides handed b a link (undo in the TUI, restore in the CLI).
        let merged = merge_deleted_issues(&[entry(&["c"])], &base, &[entry(&["a"])]);
        assert_eq!(merged[0].issue.linked_issues, ["c", "a"]);
    }

    #[test]
    fn merge_clamps_selection_after_removal() {
        let mut project = test_project(vec![
            test_issue("a", Column::Todo),
            test_issue("b", Column::Todo),
            test_issue("c", Column::Todo),
        ]);
        project.cursor.rows[0] = 2; // pointing at 3rd issue

        // External change removes 2 issues
        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![test_issue("a", Column::Todo)],
        };
        project.merge_external_state(file_state);

        assert_eq!(project.issues.len(), 1);
        assert_eq!(project.cursor.rows[0], 0, "row clamped to valid range");
    }

    #[test]
    fn merge_empty_file_removes_all() {
        let mut project = test_project(vec![
            test_issue("a", Column::Todo),
            test_issue("b", Column::InProgress),
        ]);

        let file_state = AppState::default();
        project.merge_external_state(file_state);

        assert!(project.issues.is_empty());
    }

    #[test]
    fn merge_empty_memory_adds_from_file() {
        let mut project = test_project(vec![]);

        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: vec![test_issue("new", Column::Todo)],
        };
        project.merge_external_state(file_state);

        assert_eq!(project.issues.len(), 1);
        assert_eq!(project.issues[0].id, "new");
    }

    #[test]
    fn merge_identical_state_is_noop() {
        let issues = vec![
            test_issue("a", Column::Todo),
            test_issue("b", Column::InProgress),
        ];
        let mut project = test_project(issues.clone());

        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: issues.clone(),
        };
        project.merge_external_state(file_state);

        assert_eq!(project.issues.len(), 2);
        assert_eq!(project.issues, issues);
    }

    #[test]
    fn merge_updates_base_issues() {
        let mut project = test_project(vec![test_issue("a", Column::Todo)]);

        let new_issues = vec![
            test_issue("a", Column::Todo),
            test_issue("b", Column::InProgress),
        ];
        let file_state = AppState {
            last_prune_at: None,
            deleted_issues: Vec::new(),
            issues: new_issues.clone(),
        };
        project.merge_external_state(file_state);

        assert_eq!(
            project.base_issues, new_issues,
            "base_issues updated to file contents"
        );
    }

    // ================================================================
    // Message severity
    // ================================================================

    #[test]
    fn show_message_accepts_kind() {
        let mut app = test_app(vec![]);
        app.show_message("test", MessageKind::Warning);
        let (msg, kind) = app.message().unwrap();
        assert_eq!(msg, "test");
        assert_eq!(kind, MessageKind::Warning);
    }

    #[test]
    fn message_overwrites_previous() {
        let mut app = test_app(vec![]);
        app.set_error("first");
        app.set_message("second");
        let (msg, kind) = app.message().unwrap();
        assert_eq!(msg, "second");
        assert_eq!(kind, MessageKind::Info);
    }

    #[test]
    fn clear_expired_message_before_timeout() {
        let mut app = test_app(vec![]);
        app.set_message("fresh");
        assert!(!app.clear_expired_message());
        assert!(app.message().is_some());
    }

    #[test]
    fn clear_expired_message_after_timeout() {
        let mut app = test_app(vec![]);
        app.show_message_for("old", MessageKind::Info, Duration::ZERO);
        assert!(app.clear_expired_message());
        assert!(app.message().is_none());
        assert!(!app.clear_expired_message());
    }

    #[test]
    fn clear_expired_message_noop_when_no_message() {
        let mut app = test_app(vec![]);
        assert!(!app.clear_expired_message());
    }

    // ================================================================
    // PruneDialogState
    // ================================================================

    use crate::prune::PruneCandidate;

    // Orphan + clean => seeded action is Remove.
    fn make_candidate(name: &str) -> PruneCandidate {
        PruneCandidate::new(
            name.to_string(),
            Some(crate::types::WorktreeStatus {
                staged: 0,
                unstaged: 0,
            }),
            None,
            false,
        )
    }

    // Dirty => seeded action is Keep.
    fn make_dirty_candidate(name: &str) -> PruneCandidate {
        PruneCandidate::new(
            name.to_string(),
            Some(crate::types::WorktreeStatus {
                staged: 0,
                unstaged: 1,
            }),
            None,
            false,
        )
    }

    fn make_prune_dialog(candidates: Vec<PruneCandidate>) -> PruneDialogState {
        PruneDialogState::new(std::path::PathBuf::from("/x"), candidates)
    }

    #[test]
    fn prune_dialog_new_seeds_actions_from_defaults() {
        let dialog = make_prune_dialog(vec![
            make_candidate("a"),
            make_dirty_candidate("b"),
            make_candidate("c"),
        ]);
        assert_eq!(dialog.candidates[0].action, PruneAction::Remove);
        assert_eq!(dialog.candidates[1].action, PruneAction::Keep);
        assert_eq!(dialog.candidates[2].action, PruneAction::Remove);
        assert_eq!(dialog.selected, 0);
        assert!(dialog.error.is_none());
    }

    #[test]
    fn prune_dialog_move_up_at_top_is_noop() {
        let mut dialog = make_prune_dialog(vec![make_candidate("a"), make_candidate("b")]);
        assert_eq!(dialog.selected, 0);
        dialog.move_up();
        assert_eq!(dialog.selected, 0);
    }

    #[test]
    fn prune_dialog_move_down_stops_at_last_row() {
        let mut dialog = make_prune_dialog(vec![make_candidate("a"), make_candidate("b")]);
        dialog.move_down();
        dialog.move_down();
        dialog.move_down();
        assert_eq!(dialog.selected, 1);
    }

    #[test]
    fn prune_dialog_move_up_after_down_returns() {
        let mut dialog = make_prune_dialog(vec![make_candidate("a"), make_candidate("b")]);
        dialog.move_down();
        assert_eq!(dialog.selected, 1);
        dialog.move_up();
        assert_eq!(dialog.selected, 0);
    }

    #[test]
    fn prune_dialog_toggle_current_flips_action_and_clears_error() {
        let mut dialog = make_prune_dialog(vec![make_candidate("a")]);
        dialog.error = Some("old".into());
        dialog.toggle_current();
        assert_eq!(dialog.candidates[0].action, PruneAction::Keep);
        assert!(dialog.error.is_none());
        dialog.toggle_current();
        assert_eq!(dialog.candidates[0].action, PruneAction::Remove);
    }

    #[test]
    fn prune_dialog_toggle_with_no_rows_is_safe() {
        let mut dialog = make_prune_dialog(vec![]);
        // selected = 0 but no rows; toggle must not panic.
        dialog.toggle_current();
        assert!(dialog.candidates.is_empty());
    }

    #[test]
    fn prune_dialog_select_all_remove_and_keep_clear_error() {
        let mut dialog = make_prune_dialog(vec![make_candidate("a"), make_dirty_candidate("b")]);
        dialog.error = Some("err".into());
        dialog.select_all_keep();
        assert!(dialog
            .candidates
            .iter()
            .all(|c| c.action == PruneAction::Keep));
        assert!(dialog.error.is_none());

        dialog.error = Some("err2".into());
        dialog.select_all_remove();
        assert!(dialog
            .candidates
            .iter()
            .all(|c| c.action == PruneAction::Remove));
        assert!(dialog.error.is_none());
    }

    #[test]
    fn prune_dialog_counts_track_selection() {
        let mut dialog = make_prune_dialog(vec![
            make_candidate("clean"),
            make_dirty_candidate("dirty"),
            make_candidate("also-clean"),
        ]);
        // Defaults: clean rows Remove, dirty row Keep.
        assert_eq!(dialog.remove_count(), 2);
        assert_eq!(dialog.dirty_remove_count(), 0);

        dialog.select_all_remove();
        assert_eq!(dialog.remove_count(), 3);
        assert_eq!(dialog.dirty_remove_count(), 1);

        dialog.select_all_keep();
        assert_eq!(dialog.remove_count(), 0);
        assert_eq!(dialog.dirty_remove_count(), 0);
    }

    // ================================================================
    // build_candidates (name discovery itself is disk-based and tested
    // in prune.rs; these cover the live-cache enrichment)
    // ================================================================

    #[test]
    fn build_candidates_without_poll_data_defaults_keep() {
        let app = test_app(vec![]);
        let candidates = crate::prune::build_candidates(app.project(), vec!["wt-1".into()]);
        assert_eq!(candidates.len(), 1);
        // Status unknown (poll hasn't reached it) => never pre-selected.
        assert!(candidates[0].status.is_none());
        assert_eq!(candidates[0].action, PruneAction::Keep);
    }

    #[test]
    fn build_candidates_reads_status_from_live_cache() {
        let mut app = test_app(vec![]);
        app.project_mut().live.worktree_statuses.insert(
            "wt-1".into(),
            WorktreeStatus {
                staged: 0,
                unstaged: 0,
            },
        );
        let candidates = crate::prune::build_candidates(app.project(), vec!["wt-1".into()]);
        // Known-clean orphan => pre-selected for removal.
        assert_eq!(candidates[0].action, PruneAction::Remove);
    }

    #[test]
    fn build_candidates_falls_back_to_frozen_status() {
        let mut app = test_app(vec![]);
        app.project_mut().live.frozen_worktree_statuses.insert(
            "wt-frozen".into(),
            WorktreeStatus {
                staged: 0,
                unstaged: 2,
            },
        );
        let candidates = crate::prune::build_candidates(app.project(), vec!["wt-frozen".into()]);
        assert!(candidates[0].is_dirty());
        assert_eq!(candidates[0].action, PruneAction::Keep);
    }

    #[test]
    fn build_candidates_links_to_matching_issue() {
        let mut issue = test_issue("bork-1", Column::Done);
        issue.worktree = Some("wt-1".into());
        let mut app = test_app(vec![issue]);
        app.project_mut().live.worktree_statuses.insert(
            "wt-1".into(),
            WorktreeStatus {
                staged: 0,
                unstaged: 0,
            },
        );
        let candidates = crate::prune::build_candidates(app.project(), vec!["wt-1".into()]);
        assert_eq!(candidates[0].issue_id.as_deref(), Some("bork-1"));
        assert_eq!(candidates[0].issue_column, Some(Column::Done));
        // Done + clean + no session => default Remove
        assert_eq!(candidates[0].action, PruneAction::Remove);
    }

    fn linked_issue(id: &str, links: &[&str]) -> Issue {
        let mut issue = test_issue(id, Column::Todo);
        issue.linked_issues = links.iter().map(|s| s.to_string()).collect();
        issue
    }

    #[test]
    fn toggle_link_filter_sets_and_clears_anchor() {
        let mut app = test_app(vec![
            linked_issue("bork-1", &["bork-2"]),
            linked_issue("bork-2", &["bork-1"]),
        ]);
        let ctx = app.action_context();

        app.toggle_link_filter(&ctx);
        assert_eq!(
            app.active_project().filter.linked_to.as_deref(),
            Some("bork-1")
        );

        app.toggle_link_filter(&ctx);
        assert!(app.active_project().filter.linked_to.is_none());
    }

    #[test]
    fn toggle_link_filter_warns_without_links() {
        let mut app = test_app(vec![test_issue("bork-1", Column::Todo)]);
        let ctx = app.action_context();

        app.toggle_link_filter(&ctx);
        assert!(app.active_project().filter.linked_to.is_none());
        assert!(app.message().is_some());
    }

    #[test]
    fn link_filter_toggle_keeps_the_selected_issue() {
        let mut app = test_app(vec![
            test_issue("bork-1", Column::Todo),
            linked_issue("bork-2", &["bork-4"]),
            test_issue("bork-3", Column::Todo),
            linked_issue("bork-4", &["bork-2"]),
        ]);
        let ctx = app.action_context();
        app.context_project_mut(&ctx).cursor.rows[Column::Todo.index()] = 3;
        let selected = |app: &App| app.active_project().selected_issue().unwrap().id.clone();
        assert_eq!(selected(&app), "bork-4");

        app.toggle_link_filter(&ctx);
        assert_eq!(selected(&app), "bork-4");

        app.context_project_mut(&ctx).move_selection_up();
        assert_eq!(selected(&app), "bork-2");

        app.toggle_link_filter(&ctx);
        assert!(app.active_project().filter.linked_to.is_none());
        assert_eq!(selected(&app), "bork-2");
    }

    #[test]
    fn link_filter_hides_unconnected_issues() {
        let mut app = test_app(vec![
            linked_issue("bork-1", &["bork-2"]),
            linked_issue("bork-2", &["bork-1"]),
            test_issue("bork-3", Column::Todo),
        ]);
        let ctx = app.action_context();
        app.toggle_link_filter(&ctx);

        let visible = app.active_project().issues_in_column(Column::Todo);
        let ids: Vec<&str> = visible.iter().map(|(_, i)| i.id.as_str()).collect();
        assert!(ids.contains(&"bork-1"));
        assert!(ids.contains(&"bork-2"));
        assert!(!ids.contains(&"bork-3"));
    }

    /// bork-1 is an orchestrator with sub-issue bork-2, which spawned bork-3.
    /// bork-4 is a sub-orchestrator of bork-1 with its own sub-issue bork-6,
    /// and bork-5 is unrelated.
    fn roll_up_app() -> App {
        let mut orchestrator = linked_issue("bork-1", &["bork-2", "bork-4"]);
        orchestrator.kind = IssueKind::Orchestrator;
        let mut sub_orchestrator = linked_issue("bork-4", &["bork-1", "bork-6"]);
        sub_orchestrator.kind = IssueKind::Orchestrator;
        test_app(vec![
            orchestrator,
            linked_issue("bork-2", &["bork-1", "bork-3"]),
            linked_issue("bork-3", &["bork-2"]),
            sub_orchestrator,
            test_issue("bork-5", Column::Todo),
            linked_issue("bork-6", &["bork-4"]),
        ])
    }

    fn link(project: &mut Project, a: &str, b: &str) {
        for (from, to) in [(a, b), (b, a)] {
            let issue = project.issues.iter_mut().find(|i| i.id == from).unwrap();
            issue.linked_issues.push(to.to_string());
        }
    }

    fn visible_ids(app: &App) -> Vec<String> {
        app.active_project()
            .issues_in_column(Column::Todo)
            .iter()
            .map(|(_, issue)| issue.id.clone())
            .collect()
    }

    #[test]
    fn roll_up_hides_the_linked_group_but_not_orchestrators() {
        let mut app = roll_up_app();

        let toggled = app.project_mut().toggle_roll_up();

        assert_eq!(
            toggled,
            Ok("Rolled up 2 linked under bork-1, z to show".to_string())
        );
        assert_eq!(visible_ids(&app), ["bork-1", "bork-4", "bork-5", "bork-6"]);
        assert!(app.project().is_dirty());
    }

    #[test]
    fn rolling_up_a_sub_orchestrator_leaves_its_parents_issues_on_the_board() {
        let mut app = roll_up_app();
        app.project_mut().cursor.rows[0] = 3;

        let toggled = app.project_mut().toggle_roll_up();

        assert_eq!(
            toggled,
            Ok("Rolled up 1 linked under bork-4, z to show".to_string())
        );
        assert_eq!(
            visible_ids(&app),
            ["bork-1", "bork-2", "bork-3", "bork-4", "bork-5"]
        );
    }

    #[test]
    fn marking_the_linked_group_skips_rolled_up_issues() {
        let mut app = roll_up_app();
        let _ = app.project_mut().toggle_roll_up();

        app.project_mut().mark_linked_component();

        assert_eq!(
            app.project().marked_issues,
            ["bork-1", "bork-4", "bork-6"].map(String::from).into()
        );
    }

    #[test]
    fn roll_up_toggles_back_and_keeps_the_orchestrator_selected() {
        let mut app = roll_up_app();
        let _ = app.project_mut().toggle_roll_up();

        let toggled = app.project_mut().toggle_roll_up();

        assert_eq!(toggled, Ok("Showing issues linked to bork-1".to_string()));
        assert_eq!(visible_ids(&app).len(), 6);
        assert_eq!(app.project().selected_issue().unwrap().id, "bork-1");
    }

    #[test]
    fn showing_one_of_two_rolled_up_orchestrators_names_the_one_still_hiding() {
        let mut app = roll_up_app();
        let project = app.project_mut();
        link(project, "bork-2", "bork-4");
        project.issues[0].rolled_up = true;
        project.issues[3].rolled_up = true;

        let toggled = project.toggle_roll_up();

        assert_eq!(
            toggled,
            Ok("bork-4 still hides issues linked to bork-1, z on it to show".to_string())
        );
        assert_eq!(visible_ids(&app), ["bork-1", "bork-4", "bork-5"]);
    }

    #[test]
    fn roll_up_does_not_count_links_to_issues_that_are_gone() {
        let mut orchestrator = linked_issue("bork-1", &["bork-2", "bork-9"]);
        orchestrator.kind = IssueKind::Orchestrator;
        let mut app = test_app(vec![orchestrator, linked_issue("bork-2", &["bork-1"])]);

        let toggled = app.project_mut().toggle_roll_up();

        assert_eq!(
            toggled,
            Ok("Rolled up 1 linked under bork-1, z to show".to_string())
        );
        let project = app.project();
        assert_eq!(project.roll_up_summary(&project.issues[0]), Some((1, 0)));
    }

    #[test]
    fn roll_up_hides_issues_linked_later() {
        let mut app = roll_up_app();
        let _ = app.project_mut().toggle_roll_up();

        link(app.project_mut(), "bork-5", "bork-1");

        assert_eq!(visible_ids(&app), ["bork-1", "bork-4", "bork-6"]);
    }

    #[test]
    fn linking_a_marked_issue_to_a_rolled_up_orchestrator_drops_its_mark() {
        let mut app = roll_up_app();
        let project = app.project_mut();
        let _ = project.toggle_roll_up();
        project.marked_issues.insert("bork-5".into());
        link(project, "bork-5", "bork-1");

        project.drop_marks_hidden_by_roll_up();

        assert!(project.marked_issues.is_empty());
    }

    #[test]
    fn roll_up_is_refused_for_other_kinds_and_empty_groups() {
        let mut lone = test_issue("bork-1", Column::Todo);
        lone.kind = IssueKind::Orchestrator;
        let mut app = test_app(vec![lone, linked_issue("bork-2", &["bork-3"])]);

        assert_eq!(
            app.project_mut().toggle_roll_up(),
            Err("No linked issues to roll up")
        );
        app.project_mut().cursor.rows[0] = 1;
        assert_eq!(
            app.project_mut().toggle_roll_up(),
            Err("Only orchestrators can roll up their linked issues")
        );
        assert!(app.project().issues.iter().all(|issue| !issue.rolled_up));
    }

    #[test]
    fn search_and_filters_still_show_rolled_up_issues() {
        let mut app = roll_up_app();
        let _ = app.project_mut().toggle_roll_up();

        app.set_search_query("bork-3");
        assert_eq!(visible_ids(&app), ["bork-3"]);

        app.set_search_query("");
        app.project_mut().filter.linked_to = Some("bork-1".into());
        assert_eq!(
            visible_ids(&app),
            ["bork-1", "bork-2", "bork-3", "bork-4", "bork-6"]
        );
    }

    #[test]
    fn rolled_up_issues_that_need_you_are_counted_and_pass_the_attention_filter() {
        let mut app = roll_up_app();
        app.project_mut().issues[2]
            .github_pr_links
            .push(LinkedGithubPr {
                number: 7,
                imported: false,
                import_source: None,
            });
        app.project_mut().live.user_prs = vec![test_pr(7, "feature")];
        let _ = app.project_mut().toggle_roll_up();

        let project = app.project();
        assert_eq!(project.roll_up_summary(&project.issues[0]), Some((2, 1)));
        assert_eq!(project.attention_count(), 1);
        assert_eq!(project.roll_up_summary(&project.issues[3]), None);

        app.project_mut().filter.needs_you = true;
        assert_eq!(visible_ids(&app), ["bork-3"]);
    }

    #[test]
    fn a_roll_up_merged_with_a_kind_change_away_from_orchestrator_is_dropped() {
        let mut base = test_issue("bork-1", Column::Todo);
        base.kind = IssueKind::Orchestrator;
        let mut memory = base.clone();
        memory.rolled_up = true;
        let mut file = base.clone();
        let _ = file.set_kind(IssueKind::Agentic, true);

        merge_issue_fields(&mut memory, &base, &file);

        assert_eq!(memory.kind, IssueKind::Agentic);
        assert!(!memory.rolled_up);
    }

    #[test]
    fn roll_up_drops_marks_on_the_hidden_issues() {
        let mut app = roll_up_app();
        let project = app.project_mut();
        project.marked_issues = ["bork-2", "bork-5"].map(String::from).into();

        let _ = project.toggle_roll_up();

        assert_eq!(project.marked_issues, HashSet::from(["bork-5".to_string()]));
    }

    #[test]
    fn external_merge_clears_stale_link_filter() {
        let mut app = test_app(vec![
            linked_issue("bork-1", &["bork-2"]),
            linked_issue("bork-2", &["bork-1"]),
        ]);
        let ctx = app.action_context();
        app.toggle_link_filter(&ctx);
        assert!(app.active_project().filter.linked_to.is_some());

        // Simulate the anchor being deleted externally (e.g. `bork issue delete`).
        let remaining = vec![linked_issue("bork-2", &[])];
        app.context_project_mut(&ctx)
            .merge_external_state(AppState {
                issues: remaining,
                ..Default::default()
            });

        assert!(app.active_project().filter.linked_to.is_none());
    }

    #[test]
    fn external_merge_keeps_link_filter_when_anchor_survives() {
        let mut app = test_app(vec![
            linked_issue("bork-1", &["bork-2"]),
            linked_issue("bork-2", &["bork-1"]),
        ]);
        let ctx = app.action_context();
        app.toggle_link_filter(&ctx);

        let same = vec![
            linked_issue("bork-1", &["bork-2"]),
            linked_issue("bork-2", &["bork-1"]),
        ];
        app.context_project_mut(&ctx)
            .merge_external_state(AppState {
                issues: same,
                ..Default::default()
            });

        assert_eq!(
            app.active_project().filter.linked_to.as_deref(),
            Some("bork-1")
        );
    }

    #[test]
    fn link_picker_candidates_exclude_anchor() {
        let mut app = test_app(vec![
            test_issue("bork-1", Column::Todo),
            test_issue("bork-2", Column::Todo),
        ]);
        let ctx = app.action_context();
        app.open_link_picker(&ctx);

        let candidates = app.link_picker_candidates();
        let ids: Vec<&str> = candidates.iter().map(|(id, _, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["bork-2"]);
    }
}
