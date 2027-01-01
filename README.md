<div align="center">

# bork

**Terminal kanban board for orchestrating AI coding sessions across git worktrees and tmux.**

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Built With Ratatui](https://img.shields.io/badge/Built_With-Ratatui-C43AC3.svg)](https://ratatui.rs/)

</div>

---

<p align="center">
  <img src="assets/hero.png" alt="bork in a light and a dark terminal, showing the kanban board" width="720">
  <br>
  <sub>Adapts to your terminal theme (ANSI 16 colors)</sub>
</p>

## Overview

Bork is a terminal UI for managing multiple AI coding sessions. It gives you a 4-column kanban board where each issue maps to a tmux session (plus a git worktree once it has code to change) running [OpenCode](https://opencode.ai), [Claude Code](https://docs.anthropic.com/en/docs/claude-code), [Codex](https://developers.openai.com/codex), or [Pi](https://pi.dev). Switch between sessions with a keypress, see agent status at a glance, and keep your work organized. Register multiple projects and view them side-by-side in stacked swimlanes.

## Quickstart

You need [tmux](https://github.com/tmux/tmux), [git](https://git-scm.com/), a [Rust toolchain](https://rustup.rs/), and at least one AI coding agent ([OpenCode](https://opencode.ai), [Claude Code](https://docs.anthropic.com/en/docs/claude-code), [Codex](https://developers.openai.com/codex), or [Pi](https://pi.dev)).

**1. Install bork**

```bash
git clone https://github.com/villads-valur/bork.git
cd bork
cargo build --release
# Add to PATH (pick one)
ln -sf "$(pwd)/target/release/bork" /opt/homebrew/bin/bork   # macOS
sudo ln -sf "$(pwd)/target/release/bork" /usr/local/bin/bork # Linux
```

**2. Set up a project**

`bork init` creates the project in the current directory, so run it from wherever you keep your projects, not from inside the bork checkout.

```bash
cd ~/code                     # or wherever your projects live
bork init owner/repo          # GitHub shorthand
bork init git@github.com:owner/repo.git   # or SSH/HTTPS URL
```

This clones the repo, scaffolds the `.bork/` directory, and installs agent status hooks automatically.

**3. Launch**

```bash
cd repo
bork
```

Press `n` to create an issue, `Enter` to launch an agent session. You're up and running.

## Features

- **4-column kanban board** &mdash; To Do, In Progress, Code Review, Done
- **AI agent sessions** &mdash; Launch OpenCode, Claude Code, Codex, or Pi per issue in tmux popups
- **Session resumption** &mdash; Closing a tmux popup and reopening it continues the same conversation, not a fresh one
- **Real-time status monitoring** &mdash; See agent state on each card (Idle, Busy, Waiting, Error)
- **GitHub PR status** &mdash; Background polling shows checks, review status, and diff stats on cards
- **Dev server detection** &mdash; Automatically detects listening TCP ports per session and shows a 🔌 indicator on the card
- **Git worktree tracking** &mdash; Live staged/unstaged change counts and branch names
- **Tmux integration** &mdash; Auto-wraps in tmux, sessions open as 90% screen popups
- **Plan, Build, and Yolo modes** &mdash; Toggle between modes per issue; Claude, Codex, and Cursor support Yolo (skips all permission prompts)
- **Vim-style navigation** &mdash; h/j/k/l, g/G, and familiar modal keybindings
- **ANSI 16 colors** &mdash; Adapts to any terminal theme, no hardcoded RGB
- **Linear integration** &mdash; Import and attach multiple Linear issues per card, refresh their state and title on each poll, open in Linear with a keypress
- **Auto-import PRs** &mdash; Open PRs authored by you are automatically added to the Code Review column
- **Search and filter** &mdash; Type `/` to fuzzy-filter the board by title or issue ID
- **Issue kinds** &mdash; Agentic issues launch AI sessions; non-agentic "todo" items skip the agent entirely; orchestrator issues launch a coordinating agent that breaks a goal into bork issues, spawns them via `bork issue start`, and monitors their agents
- **Multi-project view** &mdash; Register multiple projects and view them in stacked swimlanes with a collapsible project sidebar
- **Zero-dependency state** &mdash; JSON file persistence with atomic writes, no database

## Screenshots

| Dark | Light |
|------|-------|
| ![bork in a dark terminal](assets/board-dark.png) | ![bork in a light terminal](assets/board-light.png) |

## Requirements

| Dependency | Purpose |
|------------|---------|
| [tmux](https://github.com/tmux/tmux) | Session management and popup overlays |
| [git](https://git-scm.com/) | Worktree status and branch detection |
| [gh](https://cli.github.com/) | GitHub PR status polling (optional) |
| [Linear](https://linear.app) | Issue import, via `LINEAR_API_KEY` or a `linear` command (optional) |
| [OpenCode](https://opencode.ai), [Claude Code](https://docs.anthropic.com/en/docs/claude-code), [Codex](https://developers.openai.com/codex), [Pi](https://pi.dev), or [Cursor](https://cursor.com/cli) (`cursor-agent` >= 2026.09.02) | AI coding agent (at least one) |
| [Rust toolchain](https://rustup.rs/) | Building from source |

Cursor needs `cursor-agent` 2026.09.02 or newer. Older builds don't have `--mode`, `--plan`, or `--trust`, and `cursor-agent` exits on any flag it doesn't know, so an old build fails at launch without a useful error. Run `cursor-agent update` to upgrade.

## Installation

### From source

```bash
git clone https://github.com/villads-valur/bork.git
cd bork
cargo build --release
```

Then symlink or copy the binary somewhere on your `$PATH`:

```bash
# macOS (Homebrew prefix)
ln -sf "$(pwd)/target/release/bork" /opt/homebrew/bin/bork

# Linux
sudo ln -sf "$(pwd)/target/release/bork" /usr/local/bin/bork
```

Verify it works:

```bash
bork --help
```

## Usage

| Command | Description |
|---------|-------------|
| `bork` | Launch the TUI kanban board |
| `bork init <repo>` | Set up a new bork project from a git repo |
| `bork import <file>` | Restore projects, boards and plans from a backup file |
| `bork install` | Install agent status hooks, and bork's skills in every registered project (`--skills`: only the skills) |
| `bork worktree <id> [slug]` | Create a git worktree for an issue |
| `bork uninstall` | Remove agent status hooks |
| `bork project list [--json]` | List all registered projects (`--json`: name, path and sidebar label) |
| `bork project add [path]` | Register a project (defaults to current directory) |
| `bork project remove [path]` | Unregister a project |
| `bork issue list` | List all issues (`--json` for structured output) |
| `bork issue create <title>` | Create a new issue |
| `bork issue start <title>` | Create an issue and start its agent (`--worktree` to create its worktree first) |
| `bork issue show <id>` | Show issue details |
| `bork issue wait <id>...` | Wait until an agent asks something, finishes its turn, fails or exits |
| `bork issue tell <id> <message>` | Send a message to an issue's running agent |
| `bork issue report <text>` | For agents: say the work is done, or with `--blocked` what it needs |
| `bork issue update <id>` | Update issue fields |
| `bork issue move <id> <column>` | Move an issue to a column |
| `bork issue archive <id>` | Kill session, run teardown, remove worktree, move to Done |
| `bork issue delete <id>` | Delete an issue (restorable for `keep_deleted_days`, 30 by default) |
| `bork issue restore <id>` | Put a deleted issue back with its id, sessions and links |
| `bork issue list --deleted` | List deleted issues that can still be restored |
| `bork issue purge <id>` / `--all` | Permanently remove deleted issues and their saved plans |
| `bork integration attach-linear <id> <identifier>` | Link a Linear ticket to an issue (can attach multiple) |
| `bork integration attach-linear-project <id> <url-or-slug>` | Link a Linear project to an orchestrator issue (can attach multiple) |
| `bork integration detach-linear-project <id> <url-or-slug>` | Unlink a Linear project from an issue |
| `bork integration attach-pr [id] <number>` | Link a GitHub PR to an issue (can attach multiple; `id` defaults to `BORK_ISSUE_ID` inside an agent session) |
| `bork config list` | Show all resolved config values |
| `bork config get <key>` | Print a resolved config value |
| `bork config set <key> <value>` | Set a config value (`--global` for the global file) |
| `bork update` | Pull latest from `main`, rebuild and update bork's skills in every registered project |
| `bork update --check` | Check whether a new version is available without pulling |
| `bork prune` | Prune stale worktrees (interactive; `--dry-run`, `--yes`, `--include`, `--exclude`) |

### `bork init`

Sets up a new bork project by cloning a repo and scaffolding the container directory structure.

```bash
bork init owner/repo                      # GitHub shorthand (clones via HTTPS)
bork init git@github.com:owner/repo.git   # SSH URL
bork init https://github.com/owner/repo   # HTTPS URL
bork init owner/repo myproject            # Custom directory name
bork init owner/repo --agent claude       # Use Claude Code instead of OpenCode
bork init owner/repo --agent codex        # Use Codex instead of OpenCode
bork init owner/repo --agent pi           # Use Pi instead of OpenCode
```

This creates:

```
repo/                        # Container directory
├── .bork/                   # Config, state, agent status
│   ├── config.toml
│   ├── state.json
│   └── agent-status/
├── main/                    # Main branch worktree (the cloned repo)
├── opencode.jsonc           # OpenCode config
└── .claude/skills/          # Agent skills for Claude Code (also in .agents/skills/ for other agents)
    ├── worktree/            # Worktree management skill
    └── bork-cli/            # CLI command reference skill
```

Agent status hooks are installed automatically and the project is registered in the global project registry (`~/.config/bork/projects.json`). The directory name defaults to the repo name, or you can pass a second argument to override it.

### `bork install` / `bork uninstall`

Bork ships with hooks that report agent status (Idle, Busy, Waiting, Error) back to the board in real time.

- **OpenCode**: Installs as a plugin
- **Claude Code**: Adds hooks to `settings.json`
- **Codex**: Adds hooks to `~/.codex/hooks.json` and enables `features.codex_hooks = true` in `~/.codex/config.toml`. Codex may ask you to trust the hooks again after they change

The Claude Code and Codex hooks run `bork agent-hook` with the bork that launched the session (exported as `BORK_BIN`), falling back to `bork` on the agent's `PATH`. Run `bork install` again after updating bork to pick up changed hooks.
- **Pi**: Installs a status extension to `~/.pi/agent/extensions/bork-status.ts`
- **Cursor**: Installs nothing, on purpose. `cursor-agent` never fires a `stop` event, so there is no Idle signal, and hooks that only ever write Busy would leave every Cursor card stuck on Busy until it greys out as quiet. With no status file, bork shows a live Cursor session as Idle instead.

`bork install` also writes the `worktree` and `bork-cli` skills to every registered project, at `.claude/skills/` (Claude Code) and `.agents/skills/` (the cross-agent standard read by Pi and others). So does `bork update`, and `bork install --skills` writes only the skills. Your edits to these two are overwritten, so put your own instructions in `AGENTS.md` or a separate skill. When `multiplexer` is `rex` or `auto` and `rex` is on `PATH`, it adds the [Rex Ctrl+q binding and palette actions](#rex-terminal-experimental) to Rex's `init.lua` as well.

These are installed automatically by `bork init`. Use `bork install` / `bork uninstall` to manage them manually.

### CLI: Managing Issues

Bork exposes its kanban board through the command line so you (or your AI agents) can create, update, and move issues without opening the TUI. The TUI picks up CLI changes within 2 seconds via its state sync mechanism.

```bash
bork issue create "Fix auth bug" --agent claude --prompt "Check the login flow"
bork issue start "Add search" --prompt "Implement search"
bork issue start "Add API route" --project my-api --prompt "Implement this in my-api"
bork issue list --column in-progress
bork issue list --json                    # machine-readable output
bork issue move bork-3 code-review
bork issue update bork-3 --title "Fix OAuth flow"
bork issue show bork-3
bork issue reset-session bork-3           # next launch starts a new agent session
bork issue update bork-3 --session <id>   # next launch resumes an existing agent session
bork issue move bork-3 done               # finish an issue, keeps its worktree
bork issue archive bork-3                 # also removes the worktree
bork issue delete bork-3                  # undo with u in the TUI, or:
bork issue restore bork-3
```

**Create options:** `--column` (todo, in-progress, code-review, done), `--agent` (opencode, claude, codex, pi), `--mode` (plan, build, yolo), `--prompt`, `--model`, `--kind` (agentic, todo, orchestrator).

**Start options:** `--prompt`, `--agent` (opencode, claude, codex), `--mode` (plan, build, yolo), `--model`, `--worktree`, `--slug`, `--base`, `--project` (registered project name or path). An issue starts without a worktree, since many only read code and the checkout of a large repo takes minutes: its agent reads `main/` and runs `bork worktree <issue-id> <slug>` when it has code to change. `--worktree` creates it before the agent starts, with a slug generated from the title, and `--slug` or `--base <branch>` imply it. A `setup_script` runs inside the worktree, before the agent starts or at the end of `bork worktree`. It never runs for a review card, whose worktree holds someone else's PR. A new worktree starts from the freshly fetched remote branch that `main/` tracks, unless `main/` has commits the remote lacks. Its branch is named `<TICKET-ID>/<slug>` when a Linear ticket is linked and `<slug>` otherwise, with a number added if that name is taken, so it can be pushed as it is.

**Following agents:** `bork issue list` prints what each agent is doing, and `bork issue show` also what it asks. With `--json` both give `agent_status`, `agent_asks` and `agent_session`. To follow several, for example from an orchestrator:

```bash
bork issue wait bork-3 bork-4             # returns when the first one stops
bork issue wait --linked bork-2           # every linked issue in progress or in review
bork issue tell bork-3 "Use the existing client instead"
```

`wait` prints the command for the next wait. Its `--after` value names the stops already reported, so an agent that is still idle isn't reported twice and a stop between two waits isn't missed. An idle agent has ended its turn, which doesn't mean its work is done. After `--timeout` (30m by default) `wait` exits with code 124.

`tell` refuses when the agent isn't running, or when it is at a permission prompt or a question, where the message could be taken as the answer. A message sent by another agent says which issue it came from. Under Rex, `wait` doesn't notice an agent that exits. Cursor reports no status, so `wait` sees it as idle, and `tell` refuses because bork can't see whether it is at a permission prompt.

Agents linked to an orchestrator are told to run `bork issue report "<what they did>"` when they finish, or `bork issue report --blocked "<what they need>"` when they can't go on. The report shows on the card, in `show` and in what `wait` prints. It is the agent's own claim, so it doesn't move the card. It stops counting when the agent gets its next prompt. OpenCode, Pi and Cursor don't tell bork about prompts, so there it counts until a `tell` (not for Cursor) or a new report. A blocked card counts as needing you, unless it is linked to an orchestrator that isn't in Done: that one hears about it first.

**Model per issue:** `--model <name>` on `create`, `start` and `update` is saved on the issue and passed to the agent as `--model <name>` on every launch and resume, e.g. `bork issue start "Review PR 42" --agent claude --model sonnet`. It replaces any `--model`/`-m` in `[agent.<name>].args`. Model names are agent-specific, so changing an issue's agent clears it. OpenCode's TUI has no `--model` flag, so `--model` on an opencode issue is an error. `bork issue update <id> --model ""` clears it.

**Lost sessions:** if an issue's conversation is gone (Claude cleans up old transcripts after `cleanupPeriodDays`; Codex, Pi and Cursor sessions go when you delete them), bork notices on launch, starts a new session with the issue's prompt, and says so in the popup title and status bar. To start fresh on purpose, run `bork issue reset-session <id> [--agent <kind>]`, or edit the issue, focus the Agent field, press Backspace and save. If that agent's session is running, it's killed. The old conversation isn't deleted. OpenCode keeps sessions in a database bork doesn't read, so its sessions are always resumed.

**Attaching a session:** to resume a conversation on another issue (say you recreated a deleted issue, or started the agent outside bork), run `bork issue update <id> --session <session-id> [--agent <kind>]`. The id is stored under the issue's agent (or `--agent`), the agent must still have that session, and only agentic issues and orchestrators take one. If that agent's session is running, it's killed so the next launch resumes the attached one.

**Archive options:** `bork issue archive <id> [--force]` kills the issue's tmux session, runs the configured `teardown_script` inside the worktree, removes the worktree, and moves the issue to Done. `--force` proceeds past a failing teardown and discards uncommitted changes.

**Integration commands** link external tickets and PRs to existing issues. You can attach multiple Linear issues and/or GitHub PRs to a single bork issue:

```bash
bork integration attach-linear bork-3 VIL-123   # link a Linear ticket
bork integration attach-linear bork-3 VIL-456   # link another Linear ticket to the same issue
bork integration attach-pr bork-3 42             # link a GitHub PR
bork integration attach-pr bork-3 43             # link another PR to the same issue
bork integration attach-linear-project bork-5 https://linear.app/acme/project/auth-1a2b3c4d5e6f
                                                 # link a Linear project to an orchestrator
bork issue start "Fix login" --linear VIL-789    # start an issue with a ticket already linked
```

All commands must be run from within a bork project directory (any directory containing or nested under `.bork/`). Issue IDs are case-insensitive.

### Updating bork

Bork checks for new versions in the background every 6 hours and shows a banner in the status bar when an update is available. Because the version check is keyed off the binary's git commit, you don't have to restart bork to keep it accurate.

```bash
bork update           # pull latest main, rebuild and update the skills (then restart bork)
bork update --check   # force a fresh check without pulling
```

`bork update --check` refreshes the cached result so a running TUI session in another terminal picks up the new banner state within seconds.

## Keybindings

### Board Navigation

| Key | Action |
|-----|--------|
| `j` / `Down` | Move selection down |
| `k` / `Up` | Move selection up |
| `h` | Focus left (within column, then wrap to previous) |
| `l` | Focus right (within column, then wrap to next) |
| `Left` | Jump to previous column |
| `Right` | Jump to next column |
| `Tab` | Jump to next column |
| `Shift+Tab` | Jump to previous column |
| `Ctrl+j` / `Ctrl+k` | Focus the swimlane below / above (when several are visible) |
| `g` | Scroll to top |
| `G` | Scroll to bottom |
| `Enter` | Open session (resume or launch if none, attach if running) |
| `Ctrl+P` | Toggle project sidebar |
| `P` | Force-sync PR statuses from GitHub |
| `Shift+B` | Back up now (see [Backups](#backups)) |
| `o` | Open the issue's PR in browser; with several PRs or a stack, open the PR picker to choose one |
| `O` | Open all PRs attached to the issue in browser, or a stack's open PRs (with marks: all marked issues' PRs) |
| `t` | Open project-root terminal in tmux |
| `/` | Search / filter board |
| `Shift+Z` | Collapse or expand the Done column (a search expands it while active) |
| `?` | Show keybinding help overlay |
| `I` | Import issue from Linear |
| `i` | Open linked Linear issue in browser (or all marked issues' Linear issues) |
| `q` / `Ctrl+c` | Ask to quit bork (agent sessions keep running) |
| `Ctrl+q` | Ask to close the bork window (bork keeps running, run `bork` to reopen). In an agent or terminal popup: back to the board |
| `Esc` / `Ctrl+q` / `Ctrl+c` | Close the open modal |

### Issue Management

| Key | Action |
|-----|--------|
| `n` | Create new issue |
| `e` | Edit selected issue |
| `d` | Delete issue (with confirmation) |
| `A` | Archive issue: kill session, run teardown, remove worktree, move to Done (with confirmation; offers to force it when the worktree is dirty or the teardown fails) |
| `x` | Kill session (with confirmation) |
| `a` | Add issue in current column |
| `H` | Move issue to previous column |
| `L` | Move issue to next column |
| `D` | Move issue directly to Done |
| `T` | Move issue directly to To Do |
| `u` | Undo the last move (within 10 seconds) |
| `W` | Reassign worktree |
| `Space` | Mark / unmark issue |
| `m` | Mark linked group |
| `z` | Roll up an orchestrator: hide the issues linked to it until you press `z` on it again |

With issues marked, `H`, `L`, `D`, `T`, `Shift+Enter`, `O`, `i`, `x`, `d` and `A` act on all marked issues instead of the one under the cursor. `x`, `d` and `A` ask once for the whole batch. `Esc` clears the marks.

### Dialog Mode

| Key | Action |
|-----|--------|
| `Tab` / `Enter` | Next field (auto-submits from last field) |
| `Shift+Tab` | Previous field |
| `Shift+Enter` | Submit from any field |
| `Ctrl+e` | Open prompt in `$EDITOR` (on Prompt field) |
| `Esc` / `Ctrl+c` | Cancel |
| `Space` / `h` / `l` | Cycle agent (on Agent field); cycle mode (on Mode field); open Linear picker (on Linear field) |
| `Backspace` | Start the selected agent's next launch in a new session, on save (on Agent field) |

### Sidebar Mode

| Key | Action |
|-----|--------|
| `j` / `Down` | Move selection down |
| `k` / `Up` | Move selection up |
| `Enter` | Focus selected project (single board view) |
| `Space` | Toggle project as swimlane (add/remove from view) |
| `Shift+J` / `Shift+K` | Move project down / up in the list |
| `Shift+R` | Rename project in bork's UI (issue IDs and tmux sessions keep the config name). Renaming back to the config name clears it |
| `Shift+D` | Remove project from the list (files stay on disk) |
| `Esc` / `Ctrl+P` | Close sidebar |

### Confirm Mode

| Key | Action |
|-----|--------|
| `y` / `Enter` | Confirm |
| `n` / `Esc` | Cancel |

## Configuration

Bork uses a single config schema in two layered locations. Project values override global values; both fall back to built-in defaults.

- Global: `~/.config/bork/config.toml` — defaults that apply to every project.
- Project: `<project>/.bork/config.toml` — per-project overrides.

`<project>` is the container directory containing `main/` and your issue worktrees. If `XDG_CONFIG_HOME` is set, the global file lives at `$XDG_CONFIG_HOME/bork/config.toml` instead.

Jump to [default agent and mode](#default-agent-and-mode), [available agents](#choose-which-agents-a-project-can-use), [default launch flags](#default-flags-for-agent-launches), [worktree scripts](#worktree-setup--teardown-scripts), or [event hooks](#event-hooks).

### Common Configuration Examples

#### Default Agent and Mode

Run these commands from anywhere inside your bork project:

```bash
# Defaults for all projects.
bork config set agent_kind claude --global
bork config set agent_mode build --global

# Override the defaults for this project.
bork config set agent_kind opencode
bork config set agent_mode plan

# Check the effective settings after merging both files.
bork config get agent_kind
bork config get agent_mode
```

The equivalent project config is:

```toml
default_agent = "opencode"
default_mode = "plan"
```

`default_agent` and `default_mode` are aliases for `agent_kind` and `agent_mode`, in config files and in `bork config`. Use one spelling for each setting in a file; if both appear, `agent_kind` and `agent_mode` take precedence. `bork config set` updates the spelling the file already uses.

These defaults apply to new issues. Without `agent_mode`, new issues start in yolo for agents that support it (claude, codex) and build for the rest. Existing issues keep their saved agent and mode. Override either when creating an issue, or update an existing one:

```bash
bork issue create "Investigate slow startup" --agent claude --mode plan
bork issue update myproject-1 --agent claude --mode build
```

#### Choose Which Agents a Project Can Use

Edit `<project>/.bork/config.toml` to offer only Claude and OpenCode in that project's agent picker, with Claude selected by default:

```toml
agents = ["claude", "opencode"]
default_agent = "claude"
```

Or run `bork config set agents claude,opencode` (add `--global` for the global file).

Use the same keys in the global file to set your usual list. A project's `agents` list replaces the whole global list, so a project can include an agent excluded globally. The list controls picker choices, not a restriction on explicit CLI `--agent` overrides.

Supported names are `opencode`, `claude`, `codex`, `pi`, and `cursor`. Only installed executables on `PATH` appear in the picker, with the default agent first and the remaining entries in configured order. If the default agent is unavailable or excluded, the picker selects the first available entry. With no `agents` setting in either file, bork detects all installed agents. An empty list (`agents = []`) leaves the picker with no agents.

#### Default Flags for Agent Launches

Edit `~/.config/bork/config.toml` to append flags whenever bork launches that agent, in any mode:

```toml
[agent.claude]
args = ["--verbose"]
```

Each flag and its value must be separate array entries. For example, a mode-specific override for Claude looks like this:

```toml
[agent.claude.mode.plan]
args = ["--permission-mode", "plan"]
```

`agent.<name>.args` adds to bork's mode flags. `agent.<name>.mode.<mode>.args` **replaces** the built-in flags for that mode; the agent's general `args` still apply afterward. Modes are `plan`, `build`, and `yolo`.

To turn off inherited extra flags for one project, put this in `<project>/.bork/config.toml`:

```toml
[agent.claude]
args = []
```

Lists replace each other per key; they are not combined. Clearing the general `args` does not clear a separate mode override. Set that mode's `args = []` to suppress its mode flags, or remove the override from both files to restore bork's built-in flags.

Flags apply when bork launches or resumes an agent process, including sessions for existing issues. They do not change an already-running process. Each argument is shell-escaped individually, so a value containing spaces stays one argument.

Launch args must be edited in the config files; `bork config set` supports the keys shown by `bork config list`. Keep top-level settings such as `default_agent` above any `[agent.*]` section headers. Alternatively, use dotted keys at the top level:

```toml
agent.claude.args = ["--verbose"]
agent.claude.mode.plan.args = ["--permission-mode", "plan"]
```

### Configuration Reference

```toml
# All keys are optional. The same schema is accepted in both files.
project_name     = "myproject"                       # project file; prefixes issue IDs and tmux sessions, so `bork config set` won't change it
agent_kind       = "opencode"                        # default agent for this project
agent_mode       = "plan"                            # default mode (plan/build/yolo) for new issues when --mode is omitted
agents           = ["opencode", "claude", "codex", "pi", "cursor"]   # allowed agent picker entries (order matters)
default_prompt   = "Check AGENTS.md for project context and start working on the issue."
review_prompt    = "Read the diff and summarize findings."  # body for individual review requests
stack_review_prompt = "Review each PR against its own base and check interactions across the stack." # stack review body
orchestrator_prompt = "Coordinate the work across issues." # body for orchestrator issues (bork appends the planning file path)
setup_script     = "npm install"                     # run inside a fresh worktree before its agent starts
teardown_script  = "docker compose down"             # run inside a worktree before `bork issue archive` removes it
auto_import_reviews      = true                      # auto-create issues from PRs you're asked to review
auto_import_authored_prs = true                      # auto-create issues from PRs you authored
done_session_ttl = 300                               # seconds a Done tmux session lingers
prune_threshold  = 10                                # offer to prune once this many worktrees are on disk
auto_prune_check_interval = 86400                    # minimum seconds between prune prompts
keep_deleted_days = 30                               # days a deleted issue stays restorable (0 = purge on the next sweep)
debug            = false                             # enable debug-only keybindings
multiplexer      = "tmux"                            # global file only: tmux, rex or auto (see below)
```

A value bork can't use (a word where a number goes, an unknown agent) is skipped, so the setting keeps the value from the global file or the built-in default.

Set `auto_import_reviews = false` (or `auto_import_authored_prs = false`) on a throwaway clone of a repo where you don't want to be pestered by PRs. Existing imported issues keep their lifecycle (completed reviews still move to Done); only new auto-imports stop. Manual import from the PR picker still works.

Resolution order (later values win): built-in defaults → `~/.config/bork/config.toml` → `<project>/.bork/config.toml` → CLI flags.

You can also read and write every setting in the reference above from the CLI (all but `project_name` can be set):

```bash
bork config list                              # show every resolved setting
bork config get auto_import_reviews           # print a single resolved value
bork config set auto_import_reviews false     # write to <project>/.bork/config.toml
bork config set agent_kind claude --global    # write to ~/.config/bork/config.toml
```

`bork config set` checks the value first and keeps the rest of the file, comments included, as it is.

A running TUI picks up project config changes within ~2 seconds. Restart bork after changing global defaults or the agent picker list.

### Themes

The board comes in two looks. Pick one in the global config, since it's about your terminal rather than the project:

```toml
# ~/.config/bork/config.toml
theme = "august"   # "classic" (default) or "august"
```

Or run `bork config set theme august --global`, then restart bork. Any other value means classic.

- **classic**: fixed-height boxed cards in boxed columns, with the agent status, PR rows and footer on every card.
- **august**: each card is as tall as what it has to say. A stopped or idle card is just its heading and title; a busy one adds what its agent is doing. A running session shows as a green `▶` before the heading, which is the card's Linear ticket, followed by the dimmed board id, when it has one. The PR summary (`#12 CI failed +40/-3`, `3 PRs · 1 merged`) sits in the bottom border with the link and comment counts, and a stack or multi-PR card gets a row for each PR with a problem. A card that needs you gets a bar on its left edge: red when something broke, green when it's ready to merge, yellow otherwise. Columns are a title on a rule, with space between cards and columns.

### Rex Terminal (experimental)

bork can host agent sessions in [Rex](https://www.superlogical.com/rex) instead of tmux. Set it in the global config only, since it depends on the terminal app rather than the project:

```toml
# ~/.config/bork/config.toml
multiplexer = "auto"   # "tmux" (default), "rex", or "auto": Rex when bork runs in a Rex terminal outside tmux
```

Or run `bork config set multiplexer auto --global`. Any other value means tmux.

With Rex, bork runs straight in your Rex tab without the `bork-tui` wrapper session. Each card's agent gets its own Rex session, with its first tab named after the card, and opening a card switches the Rex app to that session. The board keeps Rex's sidebar in step (agent sessions right after the board's session, in column order, Done collapsed), and reports cards that need you as blocked tasks on the board's tab (`OSC 7501`), so Rex marks the board in its session picker and tab header.

Rex tells bork when sessions change, so the session list refreshes at once (with a 30s poll as a safety net). Claude Code and Pi report their state to their terminal (`OSC 7501`), and bork reads those reports on top of its hook files, so their cards' status comes from the agent itself. Port badges come from each Rex terminal's own ports report.

`bork install` writes a marked block into Rex's `init.lua` (`REX_CONFIG`, else `~/.config/rex/init.lua`) and reloads Rex's config; `bork uninstall` removes it. The block ([`src/external/rex_board.lua`](src/external/rex_board.lua)) binds Ctrl+q to switch back to the board's session, which bork records in `~/.config/bork/rex-board-session`, and adds two palette actions: `New bork Card…` and `bork Card Actions…` (from an agent session: open its PR, or move the card). The actions run the `bork` on your shell's `PATH` when `bork install` runs (else the binary that ran it), since Rex.app's `PATH` may not find it; `bork install` prints which. If the file already defines `bork_board` outside the block, `bork install` leaves it alone.

Requirements and limits: the `rex` CLI must be on `PATH`, and Rex.app needs Remote Control turned on (Settings → General) so bork can switch it to a card's session. Sessions started under tmux aren't visible to a Rex board, and the other way round. With `auto`, each bork process picks for itself, so a `bork issue start` run outside Rex starts its agent in tmux; use `rex` if you also run bork from other terminals.

### Worktree Setup & Teardown Scripts

Fresh git worktrees are bare checkouts: no installed dependencies, no untracked config like `.env`. `setup_script` fixes that. When an agent session is launched for an issue with a worktree, the script runs inside that worktree first, chained with `&&` so the agent only starts if setup succeeds. Output is visible in the agent's tmux window. Bork waits for the script's exit status before recording setup as complete. A failed or interrupted setup is reported as an error and is retried when the session is recreated. Once setup succeeds, subsequent launches for that worktree skip it.

`teardown_script` is the mirror hook: `bork issue archive <id>` runs it inside the worktree before removal, for cleanup that `git worktree remove` can't do (stopping services, dropping per-worktree databases). A failing teardown aborts the archive unless `--force` is passed.

```toml
setup_script    = "npm install && cp ../main/.env .env"
teardown_script = "docker compose down"
```

Both keys accept a single shell command line and can live in either config layer. Scripts should be idempotent — setup may run again if a session is recreated for an existing worktree.

### Event Hooks

Hooks run a shell command when a card on the focused board changes. Set them in a `[hooks]` section in either config layer. Each event is set on its own, so a project can override one global hook and keep the others, and an empty command turns a global hook off for that project.

```toml
[hooks]
checks_failed     = 'terminal-notifier -message "Checks failing on $BORK_ISSUE_TITLE" -open "$BORK_PR_URL"'
pr_merged         = 'terminal-notifier -message "$BORK_ISSUE_TITLE merged"'
agent_finished    = 'if [ "$BORK_RUN_SECS" -gt 600 ]; then say "$BORK_ISSUE_ID is done"; fi'
```

| Event | Runs when |
|-------|-----------|
| `pr_opened` | the card gets its first PR |
| `pr_ready` | the card's PR is open and ready for review: opened as one, or a draft marked ready |
| `pr_merged` | the card's PR merges |
| `checks_failed` | checks on your own open PR start failing (again after they passed) |
| `changes_requested` | a reviewer requests changes on your own open PR |
| `pr_conflicting` | your own open PR (draft or not) starts conflicting with its base branch, even while checks fail or changes are requested |
| `needs_you` | the card has a new reason to need you (once per reason until the card changes column or stops needing you) |
| `card_moved` | the card changes column, by any means |
| `agent_finished` | the card's agent goes idle after a run |
| `review_requested` | a review card lands in Code Review: imported for a new request while bork runs, or brought back when you're asked again |

Every hook gets `BORK_EVENT`, `BORK_ISSUE_ID`, `BORK_ISSUE_TITLE`, `BORK_PROJECT`, `BORK_PROJECT_ROOT`, `BORK_AGENT_SESSION` (the card's agent session name) and `BORK_COLUMN`, plus `BORK_WORKTREE`, `BORK_BRANCH`, `BORK_PR_NUMBER` and `BORK_PR_URL` when the card has them. `card_moved` adds `BORK_FROM_COLUMN`, `needs_you` adds `BORK_REASON` and `agent_finished` adds `BORK_RUN_SECS`.

`BORK_ISSUE_ID` is the same variable agent sessions get, so `bork` commands in a hook act as the card: `bork integration attach-pr` defaults to it, and `bork issue start` links the new card to it.

To try a hook without waiting for the change, run it by hand for a card. It runs in the foreground with its output shown, prints the variables it got, and looks the card's PR up on GitHub. `--env` adds the variables only the change itself provides:

```bash
bork hooks fire agent_finished bork-12 --env BORK_RUN_SECS=600
```

Hooks run in the card's worktree, or the project root when it has none. They only run while the TUI is open, and only for the focused project. Changes made while bork was closed, or while the project was out of focus, are not replayed. Hooks run one at a time on a background thread, so a slow hook delays the ones queued after it; their variables describe the card when the change was seen. Each hook is killed after 60 seconds, and quitting bork kills the running one and drops the rest. Output is discarded; a failed hook is logged to `.bork/errors.log` with the last line it wrote to stderr. A `hooks.*` key that names no event, such as a typo, is noted there too.

### Backups

`bork backup` writes one file per Mac, `<path>/bork-backup-<host>.tar.gz`, holding what git doesn't cover: each opted-in project's board (`.bork/state.json`, `.bork/config.toml`), everything else in the project folder (`AGENTS.md`, `plans/`, `.claude/`, `.agents/`, `opencode.jsonc`, ...) except `main/`, worktrees, nested git checkouts and temp files, and the `.claude/planning.md` of every live issue worktree, plus your global `projects.json` and `config.toml`. Point `path` at a synced folder such as iCloud Drive and a wiped machine can get its boards and plans back; several Macs can share the folder, since each writes its own file (`<host>` is the Mac's LocalHostName from Sharing settings, lowercased, see `bork backup status`). Code in worktrees and agent transcripts are not backed up. Nested git repos inside a project folder are skipped too; if one has no remote, `bork backup` and `bork backup status` list it, since nothing else holds its content.

```toml
# ~/.config/bork/config.toml
[backup]
path = "~/Library/Mobile Documents/com~apple~CloudDocs/bork"  # absolute or ~/

# <project>/.bork/config.toml: nothing is backed up until a project opts in
[backup]
enabled = true
```

```bash
bork backup                     # all opted-in projects -> <path>/bork-backup-<host>.tar.gz
bork backup --project bork      # just one project -> <path>/bork-backup-<host>--bork.tar.gz
bork backup --dry-run           # print the file path and its contents, write nothing
bork backup status              # opted-in projects, last run, result and size per file
```

Archive and prune keep issue plans: before they remove a worktree, its `.claude/planning.md` is copied to `plans/<issue-id>/planning.md` in the project container, so it lands in the next backup. A worktree no issue claims (for example one whose issue was deleted) gets `plans/_orphans/<worktree>/planning.md` instead. If the copy fails, the worktree is kept: the TUI asks whether to remove it anyway, and `bork issue archive` / `bork prune` need `--force` (a plan lost that way is noted in `.bork/errors.log`). Deleting an issue also removes its `plans/<issue-id>/` folder.

Backups run once a day automatically while the TUI is open and whenever you run `bork backup`. The file is replaced atomically and left untouched when nothing changed since the last backup. A file bork can't read (or a corrupt `.bork/state.json`) fails the run and keeps the previous backup. The last result per file is stored in `~/.config/bork/backup.json`.

The TUI checks shortly after startup and then hourly, and runs a backup when none has succeeded in the last 24 hours. Press `Shift+B` to back up right away. The header stays quiet while backups work, and shows a warning when the last run failed (the error also goes to `.bork/errors.log` of each opted-in project) or when no backup has succeeded in over 48 hours. Like `bork backup`, it also warns when a backup skips a git repo that has no remote, since nothing else holds that repo.

#### Restoring

After a wipe, install bork and run `bork import` with the path of a backup file from your synced folder (any name works, so another Mac's file is fine too). Without a path it uses this Mac's `bork-backup-<host>.tar.gz` in the configured backup `path`:

```bash
bork import <backup-file>                    # every project, back to its recorded path
bork import                                  # this Mac's backup file in the configured path
bork import <backup-file> --root ~/code      # restore to ~/code/<name> instead
bork import <backup-file> --project bork     # just one project
bork import <backup-file> --dry-run          # print what would be cloned, written and registered
bork import <backup-file> --force            # restore over existing directories
```

For each project it clones the repo into `main/` (on the default branch, with your other remotes added back), restores the board and container files, moves each worktree plan to `plans/<issue-id>/planning.md` (it wins over an older copy saved there) and registers the project (with its sidebar label). Worktrees aren't recreated: issues that had one keep their prompt, column and links but lose the worktree, and the summary lists their branches so you can reopen them from the pushed branch. Agent sessions are dropped, since transcripts aren't in the backup, except ones the board you're restoring over still has. Without a clone URL, or when the clone fails, the board and docs are still restored and the summary says so. If one project fails part-way, the others still run and the command exits with an error after the summary. Your global `config.toml` is restored only when you don't have one yet; `--project` leaves it alone. The global agent hooks are installed like `bork init` does (project skills come back from the backup).

Import refuses to touch an existing project directory unless you pass `--force`, and refuses a project whose name is already registered at another path (both would share issue ids and tmux sessions). Even then it never deletes `main/` or worktrees and never replaces a plan that already exists in `plans/`, so re-running it is safe. It does overwrite the other restored files, so the board goes back to the backup's version: the old board is kept as `.bork/state.json.pre-import-<time>` (a re-run that changes nothing saves nothing) and the summary names any issues that weren't in the backup. A replaced project `.bork/config.toml` or global `config.toml` is kept the same way. Files are never restored into a git checkout (`main/`, worktrees, any nested repo), and a target that is a symlink, a repo itself, or an existing directory inside a repo is refused. A failed clone or project makes the command exit non-zero after the summary. To look inside a backup by hand:

```bash
tar -tzf bork-backup-<host>.tar.gz                       # list the contents
tar -xzOf bork-backup-<host>.tar.gz manifest.json        # host, projects, repos, issues
tar -xzf bork-backup-<host>.tar.gz -C /tmp/bork-restore  # extract everything
```

Inside, `manifest.json` describes each project (path, clone URL, default branch, issues), `projects/<name>/` holds its files with worktree plans under `_issues/<issue-id>/planning.md`, and `_global/` holds the global config.

### Agent Configuration Notes

The new/edit issue dialog hides the Agent field when only one agent is available. Pi has a single mode and no built-in mode flags; its general launch args still apply, and mode overrides can supply additional flags.

Cursor notes:

- Requires `cursor-agent` >= 2026.09.02 (`cursor-agent update`). Older builds fail at launch on the flags below.
- `--trust` is passed in every mode. Issues work in fresh worktrees, and the first run in an untrusted directory otherwise blocks on Cursor's Workspace Trust prompt.
- Plan runs with `--mode plan`, so it is enforced by Cursor, not just a prompt instruction. Build passes only `--trust`.
- `-f` is passed only in Yolo. It auto-approves every command, so bork doesn't use it to get past the trust prompt, which would make Build behave like Yolo.
- Don't put `-c` or `--cloud` in `agent.cursor.args`. Cloud agents run on Cursor's machines, not in the tmux pane, so bork can't see or track the session.

`~/.config/bork/agents.toml` from earlier versions is no longer read. Move its `agents` and `default_agent` keys into `~/.config/bork/config.toml`.

### State

Issue data is stored in `.bork/state.json` as a flat JSON array. Writes are atomic (write to temp file, then rename) so state is never corrupted even if bork crashes.

Agent status files are written to `.bork/agent-status/` by the hooks installed with `bork install`.

### Global Project Registry

Bork maintains a registry of all your projects at `~/.config/bork/projects.json`. Projects are automatically registered when you run `bork init` or launch the TUI. Projects whose directories no longer exist are automatically removed from the registry. You can also manage it manually with `bork project add`, `bork project remove`, and `bork project list`.

## Agent Status Indicators

Each issue card shows the current agent status:

| Symbol | Status |
|--------|--------|
| `◌` | Stopped (no session) |
| `○` | Idle |
| `●` | Busy |
| `◈ question`, `◈ approve Bash` | Waiting for you (Claude Code and Codex) |
| `◉ replied 12m ago`, `◉ asked 12m ago` | Idle, with a reply you haven't read |
| `○ done 5m ago`, `◈ blocked 5m ago` | What the agent reported with `bork issue report`, with its text below |
| `✗` | Error |
| `◌ agent exited` | The session is open but the agent has quit, leaving its shell |
| `● busy · quiet 2h` (grey) | The agent said it was busy and has reported nothing for 30 minutes or more |
| `○ no status` | The agent hasn't reported since its session started |
| `🌿` | Worktree branch detected |
| `🔌` | Dev server listening on a TCP port |

A waiting card counts as needing you. When the card has a free row, the question or the command to approve is shown under the status. An unread reply stays marked until you open the session, and if its last line is a question (`asked`), that question is shown under the status too. It does not count as needing you, and the header shows it separately as `◉ N unread`. Unread replies need tmux and a Claude Code or Codex agent, and a restart of bork can mark a reply you read while attached as unread once.

Bork doesn't guess when it can't tell what an agent is doing. A status written before the session started is ignored, an agent that quit shows as exited whatever it last reported, and a long silence after Busy shows as a greyed-out busy with how long it has been quiet instead of flipping to Idle. None of these counts as needing you. These checks need tmux.

Cursor sessions only ever show Stopped, Idle or exited. Bork installs no Cursor hooks (see [`bork install`](#bork-install--bork-uninstall)), so both states come from whether the tmux session is alive, and Busy and Waiting never appear.

## GitHub PR Integration

Bork checks linked PRs, attached stacks, and issue worktree branches through the `gh` CLI. Status requests run in this order: Code Review (every minute), In Progress (every two minutes), To Do (every five minutes), then Done. Done PRs refresh hourly, or daily when already merged/closed, with at most 50 Done PR lookups per five-minute cycle.

Review requests are discovered and imported automatically in the background every minute. Authored PR discovery runs every five minutes. Both respect their existing auto-import settings. The repository-wide recent-PR list and stack discovery load only when you open the GitHub picker; unrelated stacks do not trigger status lookups.

Results and retry timing are cached in `.bork/github-cache.json`, so reopening Bork reuses fresh data. Requests are deduplicated and batched, failures back off, and rate limiting pauses the queue. Manual refresh bypasses normal freshness intervals, with a short cooldown to coalesce repeated key presses. Loading uses the existing spinner and keeps cached content visible.

You can link multiple GitHub PRs to a single bork issue, either via the TUI dialog (multi-select picker) or the CLI (`bork integration attach-pr`). Cards show all linked PR numbers.

Each card shows PR status when a matching PR is found:

| Element | Meaning |
|---------|---------|
| `#42, #43` | PR numbers (multiple when linked) |
| `✓` (green) | CI checks passing |
| `✗` (red) | CI checks failing |
| `◌` (yellow) | CI checks pending |
| `●` (green) | Review approved |
| `●` (red) | Changes requested |
| `○` (yellow) | Review required |
| `+12/-3` | Lines added/removed |
| `✎3` (yellow, bottom line) | Unresolved comments: open review threads on the card's open PRs plus unposted tuicr drafts |

Cards with unresolved comments also count as needing you. Review threads from bots count too; plain PR conversation comments don't. With tuicr installed, its drafts count until you post them with `:submit` or clear them with `:clearc`. Cards in Done never need you, even if their PR is still open.

The `gh` CLI must be installed and authenticated. If `gh` is not available or the repo is not on GitHub, PR polling is silently skipped.

### Merge queues

Your own PRs show where they are in a merge queue. Bork reads GitHub's native merge queue and [Trunk](https://trunk.io/merge-queue) (from the `Trunk Merge Queue` check Trunk posts on the PR, so no Trunk token is needed).

| Badge | Meaning | Needs you |
|-------|---------|-----------|
| `⧖ queued` (dim) | Waiting its turn, or passed and about to merge | No |
| `⧖ testing` (blue) | The queue is running checks on it | No |
| `✗ queue failed` (red) | The queue removed it after a failed run | Yes |
| `⧖ dequeued` (yellow) | Cancelled before it merged (Trunk only) | Yes |

While a PR is in a queue, its queue badge takes the place of the status badge (`✗ CI`, `↩ review`, `✓ merge`). The PR line's CI and review icons stay, so a failed Trunk run also shows a red CI `✗`, since Trunk's check is part of the CI result. GitHub clears its queue entry once it removes a PR, so a PR dropped from GitHub's queue goes back to its normal badges. Trunk's check stays on the commit, so its failed and dequeued badges last until you push a new commit or re-queue. A PR Trunk hasn't admitted yet (not ready) has no check, so it shows its normal status.

### Attached PR stacks

The GitHub picker marks PRs that belong to a stack. **Enter** still imports or
attaches only the selected PR. **Ctrl+S** imports the whole stack, or toggles its
attachment when editing an issue. Typing continues to search, including `s`.
An issue can follow one stack alongside its existing individual PR links.

An attached stack follows GitHub's current membership. Its card summarizes CI
across open PRs, with failures, pending checks, and unknown checks shown separately.
Small stacks show connected PR rows; larger stacks show a count and check summary.
Merged and closed PRs remain visible in the expanded list. Stack cards omit diff
counts. Individual PRs show additions/deletions, or `draft` while still in draft.
Linked issues and Linear IDs sit at bottom-left. Selecting a stack issue shows
`s view stack` in the app shortcut bar.
Orchestrator and todo cards show their type beside the issue ID in the border.

Stack controls appear only when the repository supports GitHub's stack API;
no CLI extension is required. Without `gh`, live GitHub details are hidden and
saved links remain editable. Loading is separate from errors. Failed refreshes
keep cached status and show the error in the picker or stack details.

- **s** (or **o** on the board) expands the stack into a scrollable panel; **j/k** navigates and **Esc** closes.
- **o** opens the selected PR; **O** opens all open PRs in the attached stack, in stack order. **O** does the same from the board.
- **R** reviews each open PR separately with `tuicr pr <number>`. After exiting a
  review, press Enter for the next PR or `q` to stop. This needs a tuicr version
  with the `pr` subcommand; an issue worktree is not required.
- **P** refreshes GitHub data. When stack data is unavailable, stack-wide actions
  wait for a successful refresh rather than opening a partial list.

To detach a stack, edit the issue, focus GitHub, and press Backspace. Existing
individual PR links remain attached. Issues without a stack keep their existing
browser and review shortcuts.

### Automatic stack reviews

A review request on any member imports one card for the stack. Bork checks stack membership before importing individual PRs, deduplicates repeated results, and fetches only the stacks referenced by your review requests. Only review requests addressed directly to you qualify. Team-only requests and mentions do not fill your personal review column.

The stack detail view marks members that need your review. Automatic stack cards move to Done when no member has an outstanding request and return to Code Review when a new request arrives. Failed or incomplete discovery preserves the previous state. Manually attached stacks keep their existing lifecycle.

`stack_review_prompt` is separate from `review_prompt`. Set it in `~/.config/bork/config.toml` or the project's `.bork/config.toml`; the project value wins. Bork appends the ordered PR list, URLs, and which members need your review. Custom prompts edited on individual cards are preserved.

Untouched automatic PR cards can be consolidated into a stack card. Explicit PR-only attachments and edited cards are preserved, and Bork avoids creating a stack card over them. In that case, each other requested member gets its own card so no request goes missing. Cards in Done are left alone.

## Linear Integration

Set `LINEAR_API_KEY` to a [Linear personal API key](https://linear.app/settings/api):

```sh
export LINEAR_API_KEY="lin_api_..."
```

It belongs in your shell profile rather than `config.toml` — that file lives
inside the project directory and is easy to commit by accident. bork only reads
your assigned issues and open projects, so a read-scoped key is enough.

With a key set, bork polls your assigned issues and open projects every 45 seconds and enables:

- **Import issues** &mdash; Press `I` to open a fuzzy-search picker of your assigned Linear issues. Imported issues use the Linear identifier as the bork issue ID (e.g. `BORK-14` becomes `bork-14`).
- **Attach issues to a card** &mdash; In the issue dialog, the Linear field opens a multi-select picker; Enter toggles selection, Backspace removes the last item. `bork integration attach-linear <issue-id> <identifier>` does the same from the CLI, and one card can hold several Linear issues.
- **Linear projects on orchestrators** &mdash; The picker's Projects tab imports a Linear project as an orchestrator issue named after it. On an orchestrator, the dialog's Projects field attaches more. The orchestrator's prompt lists its projects and tells it to read their description, documents, milestones and tickets for context, and to link a ticket with `bork issue start --linear <ticket>` when an issue it starts covers one. Only orchestrators carry projects; switching an issue to another kind drops them.
- **Open in Linear** &mdash; Press `i` to open all linked Linear issues in your browser.
- **State refresh** &mdash; Linear issue state is re-read on each poll cycle, and imported issues follow their Linear title. Nothing is written back to Linear.

Unlike GitHub PRs, Linear issues are never auto-imported — the poll only fills
the picker, so the board changes when you press `I` and not before.

A failing poll surfaces its reason on the status line (an expired key, a wrong
scope), and leaves the previous issue list in place.

### Using a `linear` command instead

A `linear` executable on `PATH` is used in preference to the API. It has to
answer `linear --version`, and print the JSON response to
`linear api '<graphql query>'`. Linear publishes no official CLI, so this suits
a wrapper you have written yourself.

With neither a key nor that command, all Linear features are silently disabled.

## Multi-Project View

When you have two or more projects registered, bork enables a project sidebar and swimlane view for managing multiple projects from a single TUI instance.

<p align="center">
  <img src="assets/swimlanes-dark.png" alt="bork swimlane view" width="720">
  <br>
  <sub>Three projects stacked as swimlanes — Ctrl+j/k moves focus between boards</sub>
</p>

### Getting Started

Projects are registered automatically when you run `bork init`. To add existing projects:

```bash
cd ~/projects/my-app
bork project add               # Register the current directory

bork project add ~/projects/other-app   # Register a specific path
bork project list                        # See all registered projects
```

A project must have a `.bork/` directory (created by `bork init`) to be registered.

### Project Sidebar

Press `Ctrl+P` to open the sidebar. It lists all registered projects with status markers:

| Marker | Meaning |
|--------|---------|
| `◆` | Focused project (has workers running) |
| `▪` | Visible as a swimlane |
| `●` | Has active agent sessions (yellow) |

Use `j`/`k` to navigate, then:

- **`Enter`** &mdash; Focus the selected project. This switches to a single board view showing only that project.
- **`Space`** &mdash; Toggle the selected project as a swimlane. This adds or removes it from the stacked view. You can have up to 3 projects visible at once.
- **`Esc`** or **`Ctrl+P`** &mdash; Close the sidebar.

### Swimlane View

When multiple projects are visible as swimlanes, their kanban boards are stacked vertically. Card sizes adapt to the available space:

| Projects Visible | Card Height | Detail Level |
|------------------|-------------|--------------|
| 1–2 | Full (5 content lines) | Title, status, up to two PR rows, footer |
| 3 | Medium (4 content lines) | Title, status, PR summary, footer |

Use **`Ctrl+j`** / **`Ctrl+k`** to move focus to the swimlane below / above. The cursor stays in the same column. The focused swimlane has a highlighted header and receives all keyboard input (navigation, issue management, etc.).

The footer shows which swimlane is active and its position (e.g. `legora (2/3)`).

### How It Works

- Each visible swimlane gets its own set of background workers polling for git status, PR data, and session info. Live data appears within a few seconds of adding a swimlane.
- When you switch between projects, the previous project's data is cached. Switching back shows the cached data immediately while fresh data loads.
- The activity poller checks agent status files for all registered projects every 5 seconds, updating the sidebar markers.

### Single-Project Mode

If only one project is registered, bork works exactly as before. There is no sidebar, no swimlane UI, and no changes to the keybindings or behavior.

## Dev Server Detection

Bork automatically detects dev servers (or any process listening on a TCP port) running inside tmux session terminals. A dedicated background worker polls every 5 seconds by cross-referencing:

1. **tmux pane PIDs** (`tmux list-panes -a`)
2. **Listening TCP ports** (`lsof -iTCP -sTCP:LISTEN`)
3. **Process tree** (`ps -eo pid,ppid`)

When a listening port is traced back to a tmux session's process tree, the card shows a 🔌 indicator in the bottom-right corner. This works with any dev server setup (Next.js, Vite, Rails, etc.) with no configuration required.

## Project Layout

Bork uses a container directory pattern where the project root is not itself a git repo:

```
myproject/                   # Container directory (bork's working directory)
├── .bork/                   # Config, state, agent status
│   ├── config.toml
│   ├── state.json
│   └── agent-status/
├── main/                    # Main branch worktree
│   └── src/
├── myproject-1/             # Issue worktree
│   └── src/
└── myproject-2/             # Another issue worktree
    └── src/
```

Each issue gets its own git worktree once it has code to change (its agent creates it with `bork worktree`). Tmux sessions are named `bork-{issue-id}` with a single window running the AI agent.

## Built With

- [ratatui](https://ratatui.rs/) &mdash; TUI framework
- [crossterm](https://github.com/crossterm-rs/crossterm) &mdash; Terminal backend
- [clap](https://github.com/clap-rs/clap) &mdash; CLI argument parsing
- [serde](https://serde.rs/) &mdash; Serialization
- [anyhow](https://github.com/dtolnay/anyhow) + [thiserror](https://github.com/dtolnay/thiserror) &mdash; Error handling

## Contributors

Thanks to everyone who has contributed to bork!

<a href="https://github.com/augustsjogren"><img src="https://github.com/augustsjogren.png" width="64" height="64" alt="August Sjögren" style="border-radius: 50%"></a>

Want to contribute? Open an issue or PR &mdash; contributions of all sizes are welcome.

## License

This project is licensed under the [MIT License](LICENSE).

Made by [Villads Valur](https://valur.xyz/projects/bork).
