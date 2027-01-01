# Bork

Terminal kanban board for orchestrating OpenCode/Claude Code/Codex/Pi/Cursor coding sessions across git worktrees and tmux.

## Architecture

- **Language**: Rust (no async runtime, pure `std::thread` + `mpsc`)
- **TUI**: ratatui + crossterm
- **External tools**: tmux, git, gh, linear (optional), tuicr (optional), and the coding agents: `opencode`, `claude`, `codex`, `pi`, `cursor-agent` (all via `std::process::Command`)

### Threading Model

```
Main Thread (50ms tick event loop)
├── Shared workers (one each, app-wide)
│   ├── Tmux Session Worker (polls every 2s - one global `tmux list-sessions`; under Rex every 30s, woken by a `rex events` follower)
│   ├── Port Poll Worker (polls every 10s - listening TCP ports via lsof/ps; under Rex, each terminal's own ports report)
│   ├── Linear Worker (polls every 45s - assigned Linear issues + open projects, conditional on `linear` CLI)
│   ├── tuicr Draft Worker (polls every 10s - unposted tuicr comments, conditional on `tuicr`)
│   ├── Activity Poller (polls every 5s - agent status dirs for all registered projects, plus the Rex status overlay; feeds the sidebar's needs-you dots)
│   ├── Update Check Worker (every 6h - new-version banner, plus cache mtime poll every 2s)
│   └── Backup Worker (checks 15s after startup, then hourly; runs `backup::run` when no
│                      success in 24h or on `Shift+B`; feeds the header's backup warning)
├── Board workers (`BoardWorkers`: one ProjectWorkers set per shown board, i.e. the focused
│   │              project and each visible swimlane, all started, drained and stopped the same way)
│   ├── Agent Status Worker (polls every 2s - agent status files; under Rex, with the agents' own `OSC 7501` status records laid over them)
│   ├── Git Status Worker (adaptive: in-progress worktrees ~5s, others 15-30s, done
│   │                       skipped; per-worktree `git status` under a global
│   │                       concurrency bound + one batched `git worktree list
│   │                       --porcelain` for branches)
│   └── PR Status Worker (polls every 60s - GitHub PRs via gh api graphql)
├── Background PR Workers (per hidden project: PR poll every 180s + branch resolution
│                          every 60s into `live.background_branches`; feed the sidebar's
│                          needs-you dot and retitle cards imported from a renamed PR;
│                          no imports, assignment or cleanup)
└── Action Threads (fire-and-forget per user action)
```

The event loop is `Tui` in main.rs. `Tui::iteration` is one pass, in this order: draw, save
dirty boards, read input, apply action results, sync workers (`sync_workers`), drain worker
results (`drain_workers`, one `drain_*` method per worker), clock-driven work (`tick`). Add
a new step as a method there instead of growing one of the others.

Workers send results over per-worker `mpsc` channels drained on the main loop tick.
Results are diffed against the previous data before triggering a redraw. Every
poller runs the loop in `poller.rs` (`poller::spawn_every` for a fixed interval
and one result per poll, `poller::spawn` when a poll sends several results or
sets its own wait), so don't write another `thread::spawn` + `loop`. A poller
stops through its `Stop`: a wake channel (a message triggers an immediate poll,
queued wakes are coalesced, dropping the sender stops it; `Stop::WakeSettled`
adds a short pause so a burst of wakes gives one poll) or the shutdown flag.
While a tmux popup or external editor owns the terminal, all pollers idle via a
shared `poll_suspended` flag.

### Data Flow

```
KeyEvent → map_key_to_action() → Action → handle_action() → App mutation
```

All rendering is pure: UI functions take `&App` and produce widgets, never mutate state.

All user-facing actions act on the project in the currently focused swimlane (not necessarily the primary focused project). `handle_action()` gets it as an `ActionContext` (`app.action_context()`), read with `active_project()` and mutated with `context_project_mut(ctx)`.

### File Structure

```
src/
├── main.rs           # Entry point, CLI (clap), event loop, terminal setup, worker management
├── app.rs            # App/Project/LiveState/SidebarState structs, navigation, worktree detection
├── app/board_filter.rs # BoardFilter: which cards a project's board shows (search, linked issues, needs-you)
├── app/overlay.rs    # Overlay: what is open over the board (help, sidebar, prompt, dialog, pickers, search) and its data
├── agent_config.rs   # Agent preferences from layered config + PATH detection
├── agent_state.rs    # What an issue's agent is doing: reads the status files (`AgentStatusCache`) and resolves them (`SessionFacts`), for the board and the CLI (`AgentSnapshot`)
├── agent_wait.rs     # `bork issue wait`: block until an agent stops, with a cursor of the stops already reported
├── agent_tell.rs     # `bork issue tell`: type a message into a running agent, or refuse when it isn't at its message box
├── toml_lite.rs      # Shared minimal TOML reader and writer (`upsert`, `quote`) for config files
├── handler.rs        # Action dispatch, state mutations, dialog submit/confirm
├── undo.rs           # Single-slot undo (UndoEntry + Change variants: column moves, deletes; 10s window)
├── rex_sync.rs       # Rex only: keeps the Rex sidebar, agent tab names and needs-you records in step with the board
├── config.rs         # Config key table (`CONFIG_KEYS`), config/state persistence (atomic writes)
├── global_config.rs  # Global project registry (~/.config/bork/projects.json)
├── paths.rs          # home_dir, xdg_config_home, expand_tilde, is_executable: the only readers of HOME / XDG_CONFIG_HOME
├── clock.rs          # unix_now: seconds since the epoch, the unit of every stored timestamp
├── project_name.rs   # Which names a new project may take (`validate`): valid as a git branch part, tmux session name and folder. Checked by `bork init` and `bork project add`, never for projects already registered
├── poller.rs         # The loop every background poller runs: idle while suspended, poll, send, wait, stop
├── types.rs          # Domain types (Issue, Column, AgentKind, IssueKind, PrStatus, etc.)
├── text.rs           # Wording helpers for user-facing messages (`count_of`: "1 issue", "3 issues")
├── test_support.rs   # Test-only fixtures (test_config, test_config_named, test_issue, test_issue_titled, test_linear_issue, test_pr, test_app, test_project) and `wait_until`; use these instead of new copies
├── error.rs          # Error types
├── output.rs         # The crate's `println!`/`print!`/`eprintln!`: a closed pipe loses the text instead of panicking
├── init.rs           # `bork init` subcommand (clone repo, scaffold .bork/ directory)
├── lock.rs           # Single-instance PID file lock + signal handlers (SIGTERM, SIGHUP) + watchdog that exits when the event loop is stuck on a hung-up terminal
├── worktree.rs       # `bork worktree` subcommand (create git worktree, register with state)
├── issue_plan.rs     # Save an issue's plan before its worktree is removed; drop `plans/<id>/` on purge
├── event_hooks.rs    # `[hooks]` shell commands run on card changes (focused project only), one at a time
├── backup/           # Backups (library; `bork backup` CLI in main.rs is a thin layer)
│   ├── mod.rs        # Selection, plan/run (one tar.gz, skip when unchanged), is_due, save_issue_plan
│   ├── config.rs     # `[backup]`: enabled (project file), path (global file)
│   ├── import/       # `bork import`: mod.rs extract, checks, clone, restore board/files/plans, register; report.rs the summary
│   ├── schedule.rs   # TUI worker decisions: BackupIndicator, failure de-dup, messages (pure)
│   ├── manifest.rs   # Public manifest.json types (archive contract for `bork import`) + repo facts
│   ├── archive.rs    # Staging copy + system `tar -czf`, atomic rename, content fingerprint
│   ├── select.rs     # Container file selection, worktree detection, ephemeral excludes, issue plans
│   └── status.rs     # Last result per backup file (~/.config/bork/backup.json)
├── input/
│   ├── mod.rs
│   ├── action.rs     # Action enum (~70 variants)
│   └── keybindings.rs # KeyEvent → Action mapping (vim-style, per input mode)
├── external/
│   ├── mod.rs        # Command builders (git_command, gh_command) and git_stdout
│   ├── run.rs        # Run a command: run::status (check the exit), run::shown (output shown to the user) and run::stdout (capture), one RunError
│   ├── curl.rs       # HTTPS through `curl --config -` (request on stdin), used by linear.rs; base64
│   ├── process.rs    # process_alive, terminate_pids (SIGTERM, wait, SIGKILL), session survivors
│   ├── mux.rs        # Multiplexer facade: callers use this, not tmux.rs; picks tmux or Rex once per process (`multiplexer` global setting)
│   ├── rex.rs        # Rex backend: sessions via the `rex` CLI, one Lua snapshot per query, native agent statuses from OSC 7501 records, listening ports
│   ├── rex_config.rs # `bork install`/`uninstall`: marked block from rex_board.lua in Rex's init.lua
│   ├── tmux.rs       # Tmux session management
│   ├── agent/        # Agent session launcher + provider registry
│   │   ├── mod.rs    # Generic launcher, AgentProvider trait, AgentKind→provider dispatch, shared helpers
│   │   ├── opencode.rs # OpenCode provider (mode flags, launch/resume, session detection, hooks)
│   │   ├── claude.rs   # Claude provider
│   │   ├── codex.rs    # Codex provider
│   │   ├── pi.rs       # Pi provider
│   │   ├── cursor.rs   # Cursor provider (`cursor-agent`; chat id via `create-chat`; no status hooks)
│   │   └── handoff.rs  # Files passed between `launch_session` and the `bork issue launch` command it types into the pane
│   ├── git.rs        # Git worktree status polling
│   ├── github.rs     # GitHub PR polling via gh api graphql (per-repo identity cache)
│   ├── linear.rs     # Linear CLI integration (assigned issues and projects via graphql)
│   ├── agent_hook.rs # `bork agent-hook <agent>`: what the Claude and Codex hooks run; turns a hook payload into the status file (status, prompt, reply)
│   └── hooks.rs      # Shared hook install/uninstall helpers; install()/uninstall() iterate the registry. refresh_skills() writes `skills/` to every registered project
└── ui/
    ├── mod.rs         # Root render, layout composition, swimlane splitting
    ├── board.rs       # 4-column kanban board with adaptive card sizes
    ├── card.rs        # Issue card widget (Full/Medium sizes)
    ├── card_facts.rs  # What a card shows (PRs, attention, comments...), gathered once and unstyled for every theme
    ├── sidebar.rs     # Project sidebar with needs-you markers
    ├── dialog.rs      # New/edit issue dialog overlay
    ├── help.rs        # Help overlay (keybinding reference popup)
    ├── linear_picker.rs # Import picker for Linear issues, Linear projects, and GitHub PRs
    ├── picker.rs      # Shared list shell: `render_list` (any overlay list with a cursor) and `Picker` (search, list, footer)
    ├── status_bar.rs  # Header + footer (swimlane indicator), `footer_with_spinner`
    ├── styles.rs      # Colors, styles, shared UI utilities (ANSI 16 only): `popup`, `key_hints`, `accent_bold`
    └── theme/         # Theme trait in mod.rs (card height and drawing, column frames, gaps; `App.theme`, `by_name`), one module per theme: `classic.rs`, `august/` (`mod.rs` plus `card.rs`, the August card: content height, PR summary in the bottom border, needs-you bar)
```

### Overlays

Build overlays from the shared pieces instead of laying them out by hand:

- `styles::popup(frame, title, width, height)` clears and frames a centred overlay and returns the inner area.
- `styles::key_hints(&[(key, desc)])` builds every hint row (`Key:desc`, two spaces apart).
- `picker::render_list` draws a scrolling list with the `▸` pointer from `Vec<Line>` rows. `picker::render` with a `Picker` is the whole search-and-pick overlay. Build rows for `picker::row_width` (a `Picker`) or `picker::list_row_width` (a bare list) and size the truncated part with `picker::remaining_width`.
- `picker::footer_line` builds an overlay footer: hints on the left, a position counter on the right edge.
- `status_bar::footer_with_spinner` reserves the spinner corner of a footer row, loading or not.
- Render tests draw through `ui::test_screen(width, height, draw)` and assert on the returned rows.
- Measure text with `Span::width`/`Line::width`, not `.len()`.

## Data Model

```
App
├── projects: Vec<Project>          # All registered projects
├── focused_project: ProjectId      # Primary project (has main workers); a ProjectId is the canonical project root
├── focused_swimlane: usize         # Which swimlane receives keyboard input (index into the visible swimlanes)
├── sidebar: Option<SidebarState>   # None if single project
│   └── swimlanes: Vec<ProjectId>     # Source of truth for visible swimlanes
├── overlay: Overlay                # What is open over the board, and so where keys go (app/overlay.rs)
├── tools: Tools                    # Is Linear / tuicr installed and set up (app-wide, set once by a startup check)
└── (global UI state: message, undo, etc.)

Project
├── issues: Vec<Issue>              # Persistent (saved to state.json)
├── config: AppConfig               # From .bork/config.toml
├── label: Option<String>           # Sidebar rename from projects.json; display_name() falls back to config.project_name
├── available_agents: Vec<AgentKind> # Resolved at startup from layered config + PATH
├── cursor: BoardCursor             # Selected column and the row remembered in each (per-project)
├── filter: BoardFilter             # Which cards the board shows: search, linked-issues filter, needs-you filter, collapsed Done (app/board_filter.rs)
├── live: LiveState                 # Ephemeral worker data (sessions, git, PRs, etc.)
└── save: SaveState                 # Saved, Dirty (triggers flush to disk) or Failed (warning + next retry)
```

Key accessors:
- `app.project()` → primary focused project (has workers)
- `app.active_project()` → project in the focused swimlane (receives user actions)

`Project::filter` says which cards a board shows, and `Project::issues_in_column(column)` is the only place that applies it. The cursor, the counts, movement and every action read cards through it, so don't pass a search string around or filter `project.issues` by hand for something the user sees. The search is the same on every project: set it only with `App::set_search_query` and read it with `app.search_query()`. The linked-issues and needs-you filters are per project (`filter.linked_to`, `filter.needs_you`). The collapsed Done column (`filter.collapse_done`, `App::toggle_collapse_done`) is the same on every project, and a search unfolds it (`filter.done_collapsed()`).

`App::overlay` is the only record of what is open: help, the sidebar, a y/n prompt, the issue dialog, a picker, search. Each `Overlay` variant owns the data that exists while it is open (the dialog's fields, a picker's selection and what it is for, the prompt's message and action), so don't add an `App` field for it. The field is private to the `app` module: open an overlay with its `App` method (`open_dialog`, `open_attach_picker(tab, ctx)`, `start_confirm`, ...), and in a test that needs a state no method builds, use the test-only `app.set_overlay(..)`. Read it through the accessors (`app.dialog()`, `app.import_picker()`, `app.confirm()`, `app.sidebar_open()`, or `app.overlay()` to match on the variant), and close with `app.close_overlay()`, which goes back to what was underneath (the dialog under an attach picker, the sidebar under a help or prompt opened from it). `app.close_overlays()` drops everything. `InputMode` is derived from the overlay (`app.input_mode()`) and only picks the key map.

## Project Layout

Bork uses a container directory pattern. The project root is NOT a git repo. It holds:

```
bork/                           # container (the agent's cwd)
├── .bork/                      # bork state (config.toml, state.json)
├── AGENTS.md                   # agent instructions
├── opencode.jsonc              # opencode config
├── main/                       # main branch worktree (this repo, owns .git/)
└── {issue-id}/                 # issue worktrees (created by agent)
```

State lives in `.bork/` at the container root. Config is detected by walking up from cwd looking for a `.bork/` directory. Failures that would otherwise only flash in the status bar (currently worktree prune) are appended to `.bork/errors.log`.

## Prune

- Prune and archive never delete files themselves. `prune::execute_removals` (up to 8 worktrees at a time) and `worktree::remove_worktree_in` (archive) both end in `worktree::detach_worktree`: check `git status --porcelain` is empty, rename the directory into `.bork/trash/` and remove its record under `main/.git/worktrees/`. It refuses a dirty worktree or one with submodules (unless archive is forced, which skips the status check), a locked one and anything that isn't a worktree of `main/` (an independent clone's branches exist nowhere else). Don't swap the record removal for `git worktree prune`: after a moved project folder that drops every worktree's record.
- `worktree::empty_trash` deletes the files, one call at a time per process. Callers run it after reporting the outcome: the TUI's prune and archive threads after sending their result, the CLI (`bork prune`, `bork issue archive`) after saving the board. Leftovers from an interrupted delete go on the next removal or TUI start.
- The git poller skips Done worktrees, so the dialog opens with those as unknown (Keep) and fetches the missing statuses in the background (`prune::worktree_statuses`, `PruneDialogState::apply_statuses`). Rows the user already toggled keep their choice. `bork prune` uses the same discovery and statuses as the dialog.

## Global State

- `~/.config/bork/config.toml` — global config layer (agents allowlist, default_agent, default_mode, default_prompt, review_prompt, stack_review_prompt, orchestrator_prompt, setup_script, teardown_script, auto_import_reviews, auto_import_authored_prs, etc.). Same flat schema as `<project>/.bork/config.toml`; project values override global. `default_mode` (alias `agent_mode`) sets the default agent mode (plan/build/yolo) for new issues created via the TUI dialog or `bork issue create`/`bork issue start` when no `--mode` is given, and for imported cards (review/authored PRs, stacks, Linear, `bork worktree`), which go through `Project::new_issue`. Unset, new issues get yolo for agents that support it (claude, codex) and build for the rest (`ops::default_agent_mode`). Every key is one entry in `config::CONFIG_KEYS` (name, aliases, value type, `AppConfig` field, global-only, settable), which drives both loading (`config_from_tables`: built-in defaults from `AppConfig::defaults_for`, then the global file, then the project file; an invalid value is skipped, so it falls back to the layer below) and `bork config get|set|list`. To add a setting: the `AppConfig` field, its default in `defaults_for`, and one table entry. `[agent.<name>]` launch args (`apply_agent_launch`) and `[backup]` (`backup/config.rs`) are read separately. Write TOML files only through `config::upsert_toml_file` / `toml_lite::upsert` with `toml_lite::quote` for strings. CLI enums (`Column`, `AgentMode`, `IssueKind`, `HookEvent`) derive clap's `ValueEnum`; parse their names anywhere else with `types::parse_value_enum`. `multiplexer` (`tmux`, the default, `rex`, or `auto`: Rex inside a Rex terminal outside tmux) is global-only and read once per process (`config::multiplexer_setting`, `external::mux::backend`). `theme` (`classic`, the default, or `august`) is global-only too and read once at TUI startup (`config::theme_setting`, `ui::theme::by_name`); a new card feature has to be drawn in both `ui/card.rs` and `ui/theme/august/card.rs`.
- `~/.config/bork/projects.json` — registry of all bork projects (auto-registered, auto-pruned). Its order is the sidebar order (Shift+J/K in the sidebar). Each entry's `name` follows the config `project_name`; an optional `label` holds a rename from the sidebar (Shift+R) and is shown in the sidebar, header, lane titles and terminal title. Issue IDs and tmux session names always use `project_name`, so two projects can't share one: `global_config::ensure_name_free` refuses a name another registered project has in its config.toml. `bork init` (before the clone) and `bork project add` get it through `project_name::validate_unregistered`, where the same name at a new path only counts as a moved project when the registered folder is gone. It is also checked when registering (`register_project`, `register_if_absent`), in `bork import`, in `bork issue start` before the card is created, when the board opens on a project (`startup_project`) and at the top of `agent::launch_session` and `agent::terminate_session`, which would otherwise attach to or kill the other project's session. A registry that already holds two projects with one name still loads and backs up, but neither launches or kills a session until one is renamed. `--project` matches `name` or `label`. Removing from the sidebar (Shift+D, with a y/n prompt) only unregisters; files stay on disk.
- `~/.config/bork/bork.pid` — flock-based single instance lock

Legacy: `~/.config/bork/agents.toml` is no longer read (bork-119). A one-line stderr warning is printed if it still exists.

## Backups

- One file per Mac: `bork backup` writes `<path>/bork-backup-<host>.tar.gz` with every registered, opted-in project plus `_global/` (`projects.json`, `config.toml`); `--project` writes `bork-backup-<host>--<name>.tar.gz` with just that project. `<host>` is `backup::host_name()` (macOS LocalHostName via `scutil`, else gethostname's first label; lowercased, `[a-z0-9-]`, never `--`, cached per process) and is recorded in the manifest. Never spell the file name: use `backup::backup_file_name()` / `backup::full_backup_file()` (worker, import). Built with the system `tar` from a private staging dir, then renamed into place.
- Config: `[backup] enabled = true` is the per-project opt-in (project file only). `path` (absolute or `~/`) is global-only. No schedule setting.
- Schedule: once a day automatically plus explicit `bork backup`. `backup::is_due(now)` is true when `~/.config/bork/backup.json` has no successful full backup (`backup::full_backup_file()`) or the last success is 24h+ old (`BACKUP_MAX_AGE_SECS`); the TUI Backup Worker checks it.
- Layout and manifest: see the module docs in `backup/manifest.rs`. Those serde types are the contract for `bork import`; add fields with `#[serde(default)]` and only bump `MANIFEST_VERSION` for breaking changes.
- Per project: `.bork/state.json` + `.bork/config.toml` (symlinks followed), every container entry except `main/`, worktrees (union of `git worktree list`, `issue.worktree` and dirs with a `.git` entry), nested checkouts at any depth (dirs with a `.git` entry) and ephemeral files, plus each live worktree's `.claude/planning.md` as `_issues/<issue-id>/planning.md`. Skipped checkouts (nested at any depth, or standalone top-level clones with a `.git` dir) that have no remote are reported as `local_only_repos` in the plan, outcome and status record, and printed as a warning by the CLI.
- Unchanged content (fingerprint over manifest without `created_at` + every file) skips the write. Read errors other than NotFound fail the run and keep the previous file. The path may not be inside a registered project.
- `backup::save_issue_plan(root, issue_id, worktree_dir)` copies a worktree's plan into the container's `plans/<issue-id>/planning.md` (no-op when backups are off).
- Removal paths save plans through `issue_plan::save_before_removal`, called inside both removal primitives: `worktree::remove_worktree_in` (archive, takes the issue id) and `prune::execute_removals` (`PruneTarget` carries the issue id; orphans have none and save to `plans/_orphans/<worktree>/` via `backup::save_orphan_plan`). Don't add a removal path that bypasses them. The plan is saved before the teardown, and a failed save stops before the teardown runs, keeping the worktree (`ForceRequired::PlanNotSaved`, `RemoveOutcome::PlanNotSaved`) until forced. The TUI's force retry runs the still-due teardown for those (`ArchiveAttempt::Forced.teardown_due`); `Removal::ForceSkipTeardown` skips both the save and the teardown, so a TUI retry never overwrites the saved plan with what the teardown left (a CLI `--force` run is a fresh `Removal::Force`, which saves the current plan again). Forcing happens via the TUI y/n prompt or `--force` on `bork issue archive` / `bork prune`, and a forced loss is logged to `.bork/errors.log`. Purging a deleted issue removes `plans/<issue-id>/` (`issue_plan::remove_saved_plans` via `ops::remove_purged_plans`, backups-on projects only), which for an orchestrator is its live plan; a delete keeps it so a restore gets it back. Plan paths come from `backup::issue_plan_dir` / `PLANS_DIR`.
- Runs are serialized with a required flock on `~/.config/bork/backup.lock`.
- `bork import [file]` (`backup/import/`, see the module docs): any backup file path; without one, `backup::full_backup_file()`.
  - Before writing: `manifest.version` first; every target and name checked (duplicates, names registered elsewhere, an unreadable `projects.json`); per target, refuse a symlink, a repo, an existing dir inside a repo (real path), and a (dev, inode) clash with an earlier target.
  - Never touched: `main/`, worktrees and any checkout at the target (`select::worktree_dirs` plus any ancestor with a `.git`), plans that existed before the import (`plans/` matched case-insensitively), symlinks at the target (a symlinked `.bork/state.json` skips the board). Nothing is read or written through a symlinked directory.
  - Board: replaced under the state lock (`config::with_state_lock`, `replace_board`), against the board as it is once the lock is held, so a running TUI or another command can't lose it or be lost. Through `try_load_state`/`save_state` with `rewrite_state` (missing worktrees cleared like a prune; a session kept only when the replaced board has the same id, since OpenCode's `has_session` is always true). A replaced board, project `.bork/config.toml` or global config is kept as `<file>.pre-import-<time>` unless nothing changed (`save_pre_import` for the configs, also when the archive holds a symlink).
  - Clone via `init::clone_repo` (shared with `bork init`; a failure carries git's own message, with a hint for GitHub's SAML SSO block), default branch and recorded remote names; git args from the manifest are guarded against option injection. Only the global agent hooks are installed (`hooks::install_agent_hooks`).
  - Failures (a project, a clone or wrong branch, the global config) are reported and the rest continues; the CLI exits non-zero after the summary. A failed clone still restores and registers the project without `main/`; worktree create/remove then fail with a "clone it into main/" error (`worktree::require_main_repo`).
- TUI: the shared Backup Worker (`spawn_backup_worker` in main.rs, decisions in `backup/schedule.rs`, report handling in `App::apply_backup_report`).
  - Schedule: checks `backup::is_due` 15s after startup and then hourly, and runs `backup::run(&Selection::All)` when due or when the last run failed (`schedule::retry_or_due`, so a failed CLI run is retried hourly), after checking a path is set and some project is opted in (`try_list_projects`, so a corrupt registry or config is a failure, not "off"; turning backups off clears an old failure). The worker also retries after its own failed attempt, since some failures (an unusable `backup.lock`) aren't recorded in `backup.json`. `Shift+B` forces a run.
  - Header: renders only warnings, red when the last run failed, yellow when the last success is over 48h old (from the clock, not a worker report: the 2s state poll redraws when the warning text changes, so it shows even if the worker is stuck on the backup lock). Status is read with `backup::full_backup_record()` (keyed by the resolved path `run` records).
  - Failure reporting: a new failure (or changed error) from a real check flashes once and is appended to `.bork/errors.log` of each loaded project that isn't opted out (an unreadable config may be the failure itself); a failure already in `backup.json` at startup only sets the baseline (`startup_report`). `backup::run` never prints: a `backup.json` it couldn't write is `Outcome::status_warning` (the CLI prints it, the TUI shows it as a warning and logs it) or part of the error. If the worker thread dies, `backup_worker_stopped` releases a pending `Shift+B` and shows an error.
  - CLI pickup: the 2s state poll re-reads `backup.json` when its mtime changes, so a CLI `bork backup` updates the header without waiting for the hourly check. Skipped git repos with no remote (`local_only_repos` in the status record) get a status bar warning once per change and in every `Shift+B` result.
  - Quit: `finish_backup_before_quit` refuses new runs (`backup::stop_new_runs`) and waits up to `schedule::QUIT_WAIT` (10s) with "Finishing backup…" for a run in flight (`backup::in_flight`: from taking the lock until the result is recorded), then `backup::abort_in_flight` kills the `tar` group and removes its temp file and staging dir. A run that started before quit still writes; only an aborted write isn't recorded as a failure (`archive::aborted`), so a real failure during the wait still is.
- Stale temp files: each `backup::run` first removes, under the lock, this host's `.bork-backup-<host>….tmp.<pid>` files in the backup folder (never another Mac's: the folder may be synced) and `bork-backup-<pid>-<n>` staging dirs in `$TMPDIR` owned by this user whose pid is gone (`archive::remove_stale`). Symlinks, other names and live pids are never touched.

## Build & Run

```bash
cd main && cargo build --release
```

The binary is symlinked to `/opt/homebrew/bin/bork`.

### Testing a change with a debug build

Build in your own worktree with `cargo build` and run the result as `./target/debug/bork`. Don't build `--release` in `main/`, because that replaces the installed binary.

- bork finds its state by walking up from the cwd to the nearest `.bork/`. From inside an issue worktree that's the real project board, so `./target/debug/bork issue list`/`show` see live data and any write changes it.
- The TUI holds a global single-instance lock in `~/.config/bork/`. A debug TUI won't start while the installed one is running, so quit that one first to try your build against the real board.
- To test without touching real state, point the global config at a temp dir and run from a scratch project:

```bash
mkdir -p /tmp/bork-sandbox/proj/.bork
cd /tmp/bork-sandbox/proj
XDG_CONFIG_HOME=/tmp/bork-sandbox/xdg <worktree>/target/debug/bork issue create "test"
```

## Conventions

- External commands: run them through `external::run` (`run::stdout` to capture, `run::status` when the command owns the terminal, `run::shown` or `run::shown_status` when its output is shown to the user), normally via the tool's wrapper: `external::git_stdout(dir, args)`, `github::gh_graphql`, tmux's `tmux_run`/`tmux_stdout`, `rex`. Don't write another `.output()` + status check + lossy decode, and word a failure with `RunError::describe`. Only a streaming child, an `exec`, or a caller that needs the exit code or the running child spawns by hand, with a one-line `// Not through `run`: ...` comment saying why (and `run::check` for its finished output). In code without its own error type, `RunError::into_anyhow` words the failure.
- A closed output pipe (`bork issue start ... | head -1`) never stops a command halfway: bork's own prints go through `output.rs`, and a child that prints for the user runs through `run::shown`, because one that inherits bork's pipe gets killed by it. `tests/closed_output.rs` runs the real binary to check this.
- tmux is only spawned inside `external/tmux.rs`, so tests never hit the user's server. Each test process gets its own (`tmux::test_server`): panes run a plain `/bin/sh`, and a watchdog kills the server when the process ends. A test that creates a session holds a `tmux::KillOnDrop` for it and waits on panes with `test_support::wait_until`.
- Every tmux `-t`/`-s` value that names a session goes through `tmux::exact_target` (`=name:`, `=name:window`). A plain name also matches a session that only starts with it (`bork-5` hits `bork-51`), and `=name` without the colon falls back to another session for window and pane commands.
- HTTP goes through `external::curl` (`CurlConfig` + `curl::send`), never a hand-built curl argv.
- A file that may not exist yet is read with `config::read_or_empty` (missing means empty, like a config file) or `config::read_if_exists` (missing is `None`), not another `NotFound` match. Both return any other read error.
- `HOME` and `XDG_CONFIG_HOME` are read only in `paths.rs`. An agent's own dir comes from its provider (`agent::claude::config_dir()`, `agent::codex::codex_dir()`, `agent::pi::agent_dir()`, `agent::opencode::config_dir()`).
- Vim-style navigation: h/j/k/l for column jumping and vertical movement
- State: {project_root}/.bork/state.json (atomic writes via .tmp.{pid} + rename)
- CLI state writes go through `ops::with_state` / `ops::with_issue` (state lock, load, mutate, save when changed). Don't call `config::save_state` from CLI code (`bork import` is the exception: it writes a whole restored board, under `config::with_state_lock`), and keep slow work (teardown, git, network, session kills) outside the closure. A nested call for the same project fails rather than hanging on its own lock. The TUI mutates its in-memory board and `mark_dirty()`s instead. The event loop saves dirty projects once per tick, after the draw (`flush_dirty_projects` in main.rs): merge and save under the same state lock (skipped until the next tick while another bork command holds it), a failed save is kept on the project (`SaveState::Failed`) and retried every 5s. The footer row shows `App::save_warning()` ahead of any message and under every overlay (except while the row is taking input: a y/n prompt, search, rename) until a save works, so don't report a save failure through `set_error`. What still fails at exit is one error (`exit_report`: the terminal error, edits a session reset dropped, unsaved boards), printed after the terminal is restored. Inside the tmux wrapper the pane closes with the board, so the board writes that error to `~/.config/bork/wrapper-exit-error` and the `bork` that attached prints it and exits non-zero (`wrapper_result`).
- Key handlers never run a command or search files themselves: they `begin_busy()`, spawn a thread and send an `ActionResult` (see `submit_edit`, which kills a session before applying an edit, and `handler::open_edit_dialog`, which looks up lost sessions after the dialog is open). Every result ends one `begin_busy()`, except a launch's, which is tracked in `App.launches` (`begin_launch` / `finish_launch`, keyed by project and issue).
- Terminal: `TuiSession` (main.rs) restores the terminal and releases the instance lock when dropped, so a terminal error never returns out of `run_tui` early: the step sets `Tui::fatal` and returns `ControlFlow::Break`, which ends `Tui::run` and still runs `Tui::shut_down`. The panic hook (`tui_panic_hook`) tears the terminal down only for the UI thread; a worker's panic is shown in the status bar and logged to `.bork/errors.log`. The error a board exits with is logged there too (`record_board_exit_error`). A tmux popup is drawn over the board, so the board keeps raw mode and the alternate screen behind it and only drops the keys that arrived while it opened (`drop_pending_input`). A command that takes over the whole terminal (an editor, `tmux attach`) runs in `hand_over_terminal`, which repaints afterwards with `repaint_from_scratch`, not `Terminal::clear`, which waits on a cursor position reply and fails without one.
- Issue ids from user input are matched case-insensitively with `ops::find_issue` / `find_issue_mut` / `same_issue_id`, not a hand-written compare.
- Config: {project_root}/.bork/config.toml
- Issue IDs: {project_name}-{number} (e.g. bork-1, bork-2)
- Tmux agent sessions named: {project_name}-{issue-id}
- Wrapper tmux session: always named "bork" (single global session)
- Opencode launched at project root with --prompt for issue context

## Issue Kinds

- `Agentic` (default) — launches a coding agent in a tmux session. It starts without a worktree (`bork issue start` only creates one with `--worktree`, `--slug` or `--base`): the launch prompt tells the agent to read `main/` and run `bork worktree <id> <slug>` once it has code to change (`agent::no_worktree_yet`). `bork worktree` then runs the setup script itself and sets `setup_ran`, since no launch follows. `worktree::create_worktree_in` holds `.bork/worktree.lock` across the fetch and `git worktree add` (one at a time per project), skips the fetch when its own last full fetch is under a minute old (`fetched_recently` on `.bork/worktree-fetched`, not git's `FETCH_HEAD`, which the board's single-branch fetch also writes), so callers queued on the lock don't each repeat it, checks out with git's parallel workers unless the user set `checkout.workers`, and starts the branch from main/'s upstream when main/ is only behind it. The branch gets pushed as it is, so its name never holds the bork issue id: `worktree::free_branch_name` makes `<TICKET>/<slug>` with a linked Linear ticket (`Issue::ticket_identifier`) and `<slug>` without one, numbered when taken locally or on a remote. Nothing may read the issue from a branch name: go from `issue.worktree` to its real branch (`Project::branch_for`). The `<id>/` check in the PR import only covers worktrees made before this
- `NonAgentic` ("Todo") — plain checklist card, never launches an agent; Enter opens the edit dialog
- `Orchestrator` — launches a coordinating agent at the project root, normally with no worktree and no GitHub PR field. Its prompt comes from `orchestrator_prompt` (project overrides global, falls back to `DEFAULT_ORCHESTRATOR_PROMPT` in config.rs) instead of `default_prompt`, and bork appends the planning file path `plans/{issue-id}/planning.md`. The agent breaks the goal into issues, spawns them via `bork issue start`, and follows their agents with `bork issue wait --linked` and `bork issue tell`. Cards render with a magenta border and an `◆ orch` badge. `IssueKind::is_agentic()` is true for both `Agentic` and `Orchestrator`. Kind changes go through `Issue::set_kind()`. Crossing the orchestrator boundary (either way) keeps the agent sessions and the live tmux session, so the same conversation carries on in its new role, and sets `Issue.kind_brief_pending`: the agent is owed a brief (`agent::kind_brief`: the new role plus the prompt a fresh session of that kind gets). A live session gets it at once (`agent::deliver_kind_brief` writes it to `.bork/agent-status/kind-brief-<session>.md` and types one line pointing at it; the TUI does this on a thread via `send_kind_brief`, the CLI in `ops::tell_agent_of_kind_change`). Otherwise the next launch resumes the stored session with the brief as its prompt (`LaunchContext::brief_on_resume`, Claude and Codex only; the other agents resume without it), and the launch result clears the flag (`Issue::record_launch` for the CLI, `handler::finish_launch` via `LaunchReport::briefed_kind` for the TUI). Becoming an orchestrator unlinks the worktree only when it has no uncommitted changes and the card has no PR (the TUI reads the git poller's status, the CLI runs `git status`; unknown counts as in use). Otherwise the orchestrator keeps its worktree and PR links, its prompt tells it to finish or hand off that work, the dialog keeps showing its PR field (`DialogState::shows_github_pr`) and `bork integration attach-pr` accepts it. An orchestrator without a worktree never gets one (`bork worktree` and auto-assign skip it, `attach-pr` rejects it). Only orchestrators carry Linear projects (`Issue.linear_projects`): leaving the kind drops them, `bork integration attach-linear-project` rejects other kinds, the dialog's Projects field only appears for orchestrators, and the picker's Projects tab is offered when attaching only if the dialog is an orchestrator (importing a project from it always creates an orchestrator, so the tab shows in import mode for any card). Linked projects are appended to the orchestrator prompt as context (read the project; link tickets via `--linear` when a spawned issue covers one), not as a backlog to work through.

## Agent status

- The Claude and Codex hooks only run `bork agent-hook <agent>` (`external/agent_hook.rs`). `status_for` maps a hook payload to the status file's `AgentStatusInfo`: `prompt` is what a waiting agent asks, `replied_at` when a turn finished with a reply and `reply` the question it ends on, if its last line is one. Both card themes get their agent status from `ui/card.rs` `agent_line`: a short status, with that text on the row below it. Change status logic there, not in the hook command in `hooks.rs`. The hook never prints and never fails. It runs the binary in `BORK_BIN`, which a launch exports into the session as its own path (`process::bork_bin`, keeping a `BORK_BIN` already set), so the agent's `PATH` doesn't matter.
- A waiting status always carries an `activity` (the tool or notification kind): `resolved_agent_status` treats a waiting status without one as left by old hooks.
- Unread reply (`Project::unread_reply`): the agent is Idle and `replied_at` is later than the session was last looked at (`LiveState::session_seen`, from the session poll: now while a client is attached, else tmux's last attach, kept in memory and only moving forward). It is not an `Attention` and stays out of the needs-you count and filter. Rex reports no last look, so nothing is unread there.

- `bork issue wait` reports an agent's stop once: the cursor holds `<id>=<status>@<reported at>` per agent, and a stop counts only when two polls agree on it, since a question is reported by two hooks in a row. An idle agent that never replied, or a live one that never reported, gets 30s first: it is still starting.
- `bork issue report` saves the agent's claim on the card (`Issue.report`). A new prompt removes it (`ops::drop_report`): the Claude and Codex hooks do that on `UserPromptSubmit`, and `tell` does it for the agents without such a hook. The board reads it through `Project::agent_report`, which leaves it out while the agent works and in Done. It doesn't stop a `wait` by itself, since the turn ends right after it, except for Cursor, where the report is the only sign of a stop. Only issues linked to an orchestrator are told to report (`agent::issue_prompt`, `ops::has_orchestrator`), and only a blocked one without such an orchestrator is an `Attention` (`AgentBlocked`).
- `bork issue tell` types into the pane the agent was started in (`mux::paste_to_agent`, then `mux::press_enter` after a pause, since an Enter right behind a paste can be swallowed). Check the status again before any Enter: on a permission prompt it is an approval, and on a shell it runs the text. Don't send messages to agents with `mux::send_keys`.
- `SessionFacts::resolve` (agent_state.rs, used by `Project::resolved_agent_status` and the CLI) never shows a guess as fact. In order: no live session is Stopped; a session whose first pane has no child process is `Exited` (`tmux::sessions_at_a_shell`, after a 15s launch grace in `mux::poll_sessions`); a status file older than the session (`LiveState::session_created`) is ignored; Busy with no hook for `BUSY_UNKNOWN_AFTER_SECS` is `Unknown`; a live session with no report is `Unknown` when its provider `reports_status()`, else Idle. `Exited` and `Unknown` are derived by the board, never written by a hook, and are not an `Attention`. The session facts come with the shared session poll (`Project::apply_session_facts`) and are empty under Rex, where the old rules apply. The status is aged against the poll time (`LiveState::polled_at`), not the clock, so rendering stays pure.

## Agent Sessions

Each `Issue` stores agent session IDs in `sessions: BTreeMap<AgentKind, String>`, keyed by the agent that created them; launch/resume only reads the current agent's entry, so switching agents starts fresh while other agents' sessions stay resumable on switch-back. Agent changes go through `Issue::set_agent_kind()`, which tells the caller to kill the live tmux session but never clears the map. `launch_session()` types only `'<current_exe>' issue launch <id>` into the pane; that command (`agent::exec_launch()`) reads the issue staged by the caller in `.bork/agent-status/launch-<id>/` (falling back to state.json when run by hand), runs setup, checks `AgentProvider::has_session()` before resuming and launches fresh when the stored session is gone, builds the agent command and execs it. It reports the session id, setup result and `replaced_lost_session` back through the same dir; the caller still snapshots and detects OpenCode/Codex/Pi ids, so sequential bulk launches can't swap ids. A lost session with no new id is dropped (`forget_lost_session` in the TUI, `ops::record_launch()` when run by hand) so it isn't retried. The worktree setup script runs once per worktree: `Issue::setup_ran` is set only after the launch command reports a successful setup exit (independent of session-id capture, which can miss), cleared by `attach_worktree()` so a fresh checkout re-runs setup, and seeded only from a legacy singular `session_id` when migrating old states (a `sessions` entry next to `setup_ran: false` is normal, e.g. an attached session or a re-attached worktree). Failed or interrupted setup returns a launch error and remains eligible for retry. Any launch that fails after its tmux session exists (agent missing, setup failed, the command never reports) goes through `abandon_launch()`: the last 200 lines of the agent pane go to `.bork/errors.log` and the session is killed, because `launch_session()` only attaches to an existing session and would otherwise keep reopening the leftover shell. The edit dialog marks resumable agents with `↺`, derived live from the issue's sessions map, minus sessions `AgentProvider::has_session()` reports gone and ones the user dropped with Backspace (applied on save via `Issue::forget_session()`; `Issue::forgetting_kills_session()` says when the live session must die first, and `bork issue reset-session` uses the same pair). `bork issue update --session <id>` attaches an existing session the other way round: `ops::attach_session()` stores it under the issue's agent after any `--agent`/`--kind` change, rejects non-agentic kinds and ids `AgentProvider::has_session()` doesn't find, and stores it with `Issue::attach_session()`, which (like `set_agent_kind()`) tells the caller to kill the live session when the id changed. Claude looks for its transcript under `<claude config dir>/projects/` (`agent::claude::config_dir()`, which honours `CLAUDE_CONFIG_DIR` and is also where Claude hooks are installed); Codex and Pi search their session files by filename (`session_in`); Cursor looks for `~/.cursor/chats/*/<chat id>/`. OpenCode keeps the default (`true`): its sessions live in SQLite and are never cleaned up. Unreadable storage, including any unreadable dir or entry along the search, counts as present unless the session was found. The dialog records lost sessions by id, so a new session stored while it's open gets its `↺` back. Session teardown (kill + status-file removal) goes through `agent::terminate_session()`, which reports whether a live session actually died.

## Integration Data Model

Each `Issue` can link to multiple Linear issues and GitHub PRs via Vec fields:

- `linear_links: Vec<LinkedLinear>` — each has `id`, `identifier`, `url`, `imported`
- `linear_projects: Vec<LinkedLinearProject>` — orchestrators only; each has `id`, `slug` (Linear `slugId`), `name`, `url`, `imported`
- `github_pr_links: Vec<LinkedGithubPr>` — each has `number`, `imported`, `import_source`

Legacy singular fields (`linear_id`, `pr_number`, etc.) are kept for deserialization backward compat but marked `#[serde(skip_serializing)]`. Migration happens automatically in `load_state()`.

An imported card follows its source's title until the user edits it (`Issue::follow_imported_pr_title`, `Issue::follow_imported_linear_title`, both on one rule). What tells an edit apart is the title bork last gave the card: `pr_import_baseline.title` for auto-imported PRs, `Issue.linear_title` for Linear imports, and where neither is recorded the title the source had before the poll.

The dialog picker uses multi-select in Attach mode (Enter toggles, Backspace removes last). Import mode stays single-select (creates a new bork issue per selection).

## Event hooks

`[hooks]` in either config layer maps an event (`pr_opened`, `pr_ready`, `pr_merged`, `checks_failed`, `changes_requested`, `pr_conflicting`, `needs_you`, `card_moved`, `agent_finished`, `review_requested`) to a shell command (`AppConfig.hooks`, merged per event; an empty command turns a global hook off). Every 2s (`STATE_POLL_TICKS`), once a whole PR poll cycle and a git poll have run since startup (`LiveState.pr_poll_fresh`, `git_poll_done`, so the last session's cached PRs aren't replayed as changes), `event_hooks::due_runs` compares each card of the focused project with its snapshot (`Project::collect_hook_runs`; a card seen for the first time only records its snapshot) and queues a `HookRun` per change with a command; other projects drop their snapshots so refocusing never replays. `checks_failed` and `changes_requested` read `pr_attention` (own open PRs) and run on every rising edge; `pr_conflicting` reads the merge state directly (`Project::pr_conflicting`: own open PRs including drafts, not while queued), since `pr_attention` ranks checks and reviews above a conflict, and treats GitHub's still-computing state as unknown; `needs_you` runs once per reason until the card changes column or stops needing you. One background thread runs hooks one at a time via `sh -c` in the card's worktree (or project root) with `BORK_*` variables, kills the process group after 60s and logs failures to `.bork/errors.log` with the hook's last stderr line; `hooks.*` keys naming no event (`AppConfig.unknown_hook_keys`) are logged there once per config. `HookRunner::stop` on quit kills the running hook's group and drops the queue. Hooks get `BORK_ISSUE_ID` on purpose (CLI commands act as the card) but not `BORK_SESSION`/`BORK_STATUS_DIR`, which the agent status hooks write through; the session name is `BORK_AGENT_SESSION`. `review_requested` runs for a review import that appears after the board was first seen (`HookSnapshots.primed`, so startup imports run nothing) or moves into Code Review. PR-derived states (merged, ready, checks, changes, conflicts) keep their last value while a poll misses the PR, so its return isn't a new change. `bork hooks fire <event> <id> [--env K=V]` (`event_hooks::fire_by_hand`) runs one hook in the foreground with output shown, looking the PR up on GitHub (linked PR, else the worktree branch) since the CLI has no polls. Hooks never launch agents themselves.

## Issue Links

Issues can be tied to other issues in the same project via a symmetric `linked_issues: Vec<String>` field (each side stores the other's id, case-insensitive). Links power a board filter that narrows the view to one connected component (BFS over `linked_issues`, see `Project::linked_component` and `ops::linked_component`).

- **Auto-link on spawn**: agent sessions export `BORK_ISSUE_ID`; `bork issue start` links the new issue back to the spawning issue (or to `--link <id>`) when the target resolves in the same project. This ties an orchestrator to the sub-issues it spawns.
- **Manual links**: `bork integration link <a> <b>` / `unlink <a> <b>`, or the TUI link picker (`c`, model after `linear_picker`). Both change the link through `ops::set_linked`.
- **Filter**: `f` toggles the board to the selected issue's connected component; `Esc`/`f` clears. `bork issue list --linked <id>` does the same from the CLI.
- **Roll up**: `z` on an orchestrator sets `Issue.rolled_up` (persisted, cleared by `set_kind` and `merge_issue_fields` when it leaves the kind). The board then hides every issue reachable from it through links without passing another orchestrator (`ops::rolled_up_group`, applied in `Project::issues_in_column`), including issues linked later. So a sub-orchestrator and its issues stay visible until it is rolled up itself. Marks never stay on issues a roll-up hides (`Project::drop_marks_hidden_by_roll_up`, called after `z`, `m` and a link change in the picker). A search, the `f` filter and the `!` filter still show them. The card shows `▸ N hidden, M need you` (`Project::roll_up_summary`), and hidden issues stay in the needs-you count.
- Cards show a cyan `∞N` badge (link count). Deleting an issue strips its id from every other issue's `linked_issues` (`ops::remove_link_references`); the deleted entry keeps its own `linked_issues`, so a restore re-adds both sides (`ops::restore_deleted`).
- Any new `Issue` field (including `linked_issues`) must be added to `merge_issue_fields` in `app.rs` or concurrent TUI edits drop CLI-written values.

## Deleted Issues

A delete is soft: `ops::soft_delete` moves the issue to `AppState.deleted_issues` (`DeletedIssue { issue, deleted_at }`) with all its fields, sessions and links, and strips its id from the other issues. The tmux session is still killed, and saved plans stay until purge.

- **Undo**: a TUI delete records `Change::Delete` (bulk = one entry), so `u` restores within the 10s window. It restores only that exact entry (id + `deleted_at`) and skips it when a live issue has the id, so a CLI restore or purge since wins.
- **Restore**: `ops::restore_deleted` (CLI `bork issue restore`, and undo) puts the issue back with its original id and re-adds links on issues that still exist. A link to an issue that is still deleted is handed to that entry, so linked issues reconnect in any restore order; links to purged issues are dropped. Undo merges any external state write first (`Project::merge_external_state_if_changed`, shared with the flush), so a CLI restore or edit since the last poll wins.
- **Purge**: `bork issue purge <id>|--all`, or automatically after `keep_deleted_days` (default 30, `0` = next sweep) when the TUI loads a project and on `bork issue delete` / `list --deleted`. Purging removes `plans/<id>/`.
- **IDs**: `ops::next_issue_id` counts deleted ids too, so a new issue never takes one that could still be restored. The CLI allocates under the state lock. The TUI allocates from its in-memory board, after merging a board saved since the last poll (`read_board_before_creating` in handler.rs, call it in any new handler that creates a card). A command can still create a card between that and the TUI's save, so the two can share an id: `merge_external_state` (`renumber_new_issues_taken_in`) then moves the TUI's unsaved card to the next free number and the status bar says so. Only `{project}-{n}` ids are renumbered, since the same Linear identifier on both sides is one ticket. Every key's action goes through `run_action` in main.rs, which saves a card created since the last save before the action runs (`Project::has_unsaved_new_issue`), so no action uses an id that isn't final. While another command holds the state lock that key is dropped with a warning (the UI thread never waits for the lock), except quit.
- **Merge**: `merge_external_state` is 3-way for presence too: a memory issue is dropped only when it's in base and gone from the file, and a file issue is added only when it isn't in base (so a local delete or undo survives a concurrent CLI write). `deleted_issues` merges as a 3-way set (`merge_deleted_issues`); an entry on both sides takes the file version when memory's is unchanged, and keeps links from both when both changed (a restore can hand a link to a still-deleted entry).
- **Confirm**: the delete prompt names the issue, whether it's an orchestrator, its link count and a running session. Only `y` confirms; Enter maps to `Action::ConfirmDefault`, which is "no" for deletes and "yes" for the other prompts.

## Loading indicators

- Use the existing animated spinner for routine loading; do not add textual loaders such as `Loading...`, `Fetching...`, or `Refreshing...` to cards, rows, or modal summaries.
- Put modal spinners at the bottom-right inside the modal and the global spinner at the bottom-right of the app. Reserve their space so shortcuts, counts, and update notices cannot overlap them.
- Keep cached content visible during refresh. Spinners must track actual requests and clear on success or failure; missing tools and unsupported features must not leave a spinner running.
- Keep errors and required user actions readable as text. A spinner does not replace an error message.

## GitHub request scope

- Keep review discovery automatic in the background. It must not depend on opening the picker or wait behind the Done backlog.
- Fetch the repository-wide recent-PR list and stack discovery only when the GitHub picker is open. Board status polling covers linked PRs, attached stack members, and issue worktree branches.
- Prioritize Code Review, In Progress, To Do, then Done. Reuse `.bork/github-cache.json` across restarts, batch and deduplicate requests, and preserve retry cooldowns. Do not reintroduce a sweep of every repository stack's PR statuses.

## Merge queue status

- `PrStatus.merge_queue` comes from GitHub's `mergeQueueEntry`/`isInMergeQueue` first, then Trunk's `Trunk Merge Queue (<branch>)` check run on the head commit. `PR_FIELDS_WITH_QUEUE` asks only for the check suite of Trunk's GitHub App (id 120106), so the query stays small in repos with many checks. Review searches use plain `PR_FIELDS`, since queue state only matters on your own PRs; anything that can feed `pr_for` for your own PR must use the queue version.
- Trunk's check is part of `statusCheckRollup`, so `pr_attention` checks the queue state before CI and review. `Attention::Queue(state)` carries the state; queued/testing stay out of the needs-you count, failed/dequeued count.

## Automatic stack review imports

- Review discovery uses `user-review-requested` (direct personal requests), not `review-requested` (which includes team queues) or `involves`. Return PRs and their stack numbers atomically, after all pages succeed.
- Resolve distinct stacks before importing cards. A known stack member must never fall back to an individual automatic card while metadata is pending. Preserve explicit PR-only attachments and edited cards; when they block a stack card, import the remaining requests individually so every direct request reaches the board. Done cards neither block nor get absorbed.
- Track automatic stack review lifecycle separately from manual stack attachments. Complete only from a successful discovery with no outstanding requests; reopen on a new member request.
- Submitting a review clears your GitHub review request, so discovery also searches open PRs you `reviewed-by`. A PR where your latest opinionated review is `CHANGES_REQUESTED` counts as still pending, for both single-PR and stack cards, until you approve or it closes.
- `stack_review_prompt` has the same global/project precedence as `review_prompt`. Keep them independent and preserve per-card prompt edits.
