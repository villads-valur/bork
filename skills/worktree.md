---
name: worktree
description: Create git worktrees and register them with bork for issue tracking
---

# Worktree Management

Create and manage git worktrees in a bork project.

## Context

This is a bork project. The directory layout is:

```
project/                    # container root (this is where you are)
├── main/                   # main branch worktree (owns .git/)
├── {issue-id}-{slug}/      # issue worktrees (siblings of main/)
├── .bork/                  # bork state (do not modify directly)
├── AGENTS.md               # project instructions
└── opencode.jsonc           # opencode config
```

The `main/` directory is a regular git repo. All worktrees are created from it and live as sibling directories inside this container.

## Creating a worktree

Issues start without a worktree. Read code in `main/` while you only need to read, and create your issue's worktree once you have code to change.

Use `bork issue start` when you want to create a new issue and start another agent on it. That agent creates its own worktree when it needs one:

```bash
bork issue start "Add search" --prompt "Implement search"
```

Use `bork worktree` to create and register an existing issue's worktree, including your own. This creates the git worktree AND registers it with bork's state so the TUI can track it, then runs the project's `setup_script` in it.

```bash
bork worktree {issue-id} {slug}
```

**Example:**
```bash
bork worktree bork-14 add-worktree-support
```

This creates:
- Directory: `bork-14-add-worktree-support/` (sibling of `main/`)
- Branch: `add-worktree-support`, or `VIL-123/add-worktree-support` when that Linear ticket is linked (branched from the freshly fetched remote branch `main/` tracks, or from `main/`'s HEAD when that has commits the remote lacks)
- Updates `.bork/state.json` to link the issue to the worktree

To also create the issue if it doesn't exist:
```bash
bork worktree bork-14 add-worktree-support --title "Add worktree support"
```

## Naming conventions

- **Worktree directory**: `{issue-id}-{slug}` when a slug is provided (e.g. `bork-14-add-worktree-support`), or just `{issue-id}` without a slug. A `/` in the slug becomes `-` here
- **Branch name**: `{TICKET-ID}/{slug}` when a Linear ticket is linked (e.g. `VIL-123/add-worktree-support`), otherwise just `{slug}`. Without a slug it's made from the issue title. A name that's already taken gets a number (`add-worktree-support-2`), so read the real one with `git branch --show-current`. It never holds the bork issue ID, so push it as it is. A ticket linked later doesn't rename the branch, and older worktrees may still be on `{issue-id}/{slug}`
- Issue IDs follow the pattern `{project-name}-{number}` (e.g. `bork-1`, `bork-14`)

## Linear issues

When an issue was imported from Linear, the bork issue ID is the Linear identifier in lowercase (e.g. `vil-123` for Linear issue `VIL-123`), and the branch gets the ticket ID as Linear writes it:

```bash
bork worktree vil-123 fix-auth-flow
```

This creates:
- Directory: `vil-123-fix-auth-flow/`
- Branch: `VIL-123/fix-auth-flow`

When Linear is not used, issue IDs are regular bork IDs (e.g. `bork-14`).

## After creating a worktree

1. Create a planning file:
   ```bash
   mkdir -p {worktree-dir}/.claude
   ```
   Then create `{worktree-dir}/.claude/planning.md` with the task plan.

2. Do all work for the issue inside the worktree directory, not in `main/`.

## Listing worktrees

```bash
git -C main worktree list
```

## Finishing an issue

When the work is merged, move the issue to Done. This keeps its worktree:

```bash
bork issue move {issue-id} done
```

## Removing a worktree

Only do this when the user asks. Archiving the issue kills its tmux session, runs the project's `teardown_script` (if configured) inside the worktree, removes the worktree, and moves the issue to Done:

```bash
bork issue archive {issue-id}
```

Or forcefully if there are uncommitted changes or the teardown script fails:

```bash
bork issue archive {issue-id} --force
```

To remove a worktree manually without touching the issue:

```bash
git -C main worktree remove ../{worktree-dir}
```

## Managing issues from CLI

Use `bork issue` commands to manage issues without the TUI:

```bash
bork issue start "Spin off work" --prompt "Details..."
bork issue create "Fix the bug" --prompt "Details..."
bork issue list
bork issue move bork-1 done
bork issue show bork-1
```

See the `bork-cli` skill for full CLI reference.

## Important

- Never commit directly to `main` from a worktree. Always use feature branches.
- The `main/` worktree should stay on the `main` branch.
- Multiple worktrees can exist simultaneously for parallel work streams.
- Each worktree is a full checkout sharing the same git objects (disk efficient).
