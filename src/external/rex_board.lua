local bork_board_file = BORK_BOARD_FILE

-- The board's session id, while that session still exists.
local function bork_board_session()
  local f = io.open(bork_board_file, "r")
  local board = f and f:read("*l")
  if f then f:close() end
  if not board or board == "" then return nil end
  for _, s in ipairs(rex.call("session.list").sessions or {}) do
    if s.session_id == board then return board end
  end
  return nil
end

rex.action{
  name  = "bork_board",
  title = "Back to bork Board",
  run   = function(ctx, args)
    local board = bork_board_session()
    if board and ctx.session_id and ctx.session_id ~= board then
      rex.client.queue("session.select", { session_id = board })
      return
    end
    -- On the board, or with no board running, pass Ctrl+q (0x11) through.
    if ctx.block_id then
      rex.block.call("com.superlogical.terminal", "write", { block_id = ctx.block_id, data = "\17" })
    end
  end,
}

rex.bind("ctrl+q", "bork_board")

-- The bork that ran `bork install`, since Rex.app's PATH may not find it.
local function bork_exe()
  return BORK_EXE
end

-- Say why an action did nothing. Rex's Lua UI has only pick and input, so
-- the notice is a one-item pick.
local function bork_notice(title, detail)
  rex.ui.pick{ title = title, items = { { id = "ok", title = detail } } }
end

-- The first line of a failed `rex.exec`'s output, for a notice.
local function bork_failure(result)
  local text = result and ((result.stderr ~= "" and result.stderr) or result.stdout) or ""
  return text:match("[^\n]+") or "the command failed"
end

-- Registered projects: `name` (session prefix), `path`, and `title`, the
-- sidebar label when the project was renamed. Also why listing failed.
local function bork_projects(bork)
  local listed = rex.exec({ bork, "project", "list", "--json" })
  if not (listed and listed.ok) then
    return {}, bork_failure(listed)
  end
  local projects = {}
  for _, entry in ipairs(rex.json.decode(listed.stdout) or {}) do
    table.insert(projects, { name = entry.name, path = entry.path, title = entry.label or entry.name })
  end
  return projects
end

rex.action{
  name  = "bork_new_card",
  title = "New bork Card…",
  run   = function(ctx, args)
    local bork = bork_exe()
    local projects, failure = bork_projects(bork)
    if failure then
      bork_notice("Projects not listed", failure)
      return
    end
    local items = {}
    for _, project in ipairs(projects) do
      table.insert(items, { id = project.path, title = project.title, subtitle = project.path })
    end
    if #items == 0 then
      bork_notice("New bork Card", "No bork projects are registered")
      return
    end
    local root = rex.ui.pick{ title = "Project", items = items }
    if not root then return end
    local title = rex.ui.input{ title = "New card" }
    if not title or title == "" then return end
    local created = rex.exec({ bork, "issue", "create", "--", title }, { cwd = root })
    if not (created and created.ok) then
      bork_notice("Card not created", bork_failure(created))
    end
  end,
}

local function bork_columns()
  return {
    { key = "todo", title = "To Do" },
    { key = "in-progress", title = "In Progress" },
    { key = "code-review", title = "Code Review" },
    { key = "done", title = "Done" },
  }
end

-- The card whose agent session `session_id` is, with its project. Sessions
-- are named `<project>-<card id>`, lowercased. When no card is found and a
-- listing failed, the third value says why.
local function bork_card_of(bork, session_id)
  local label
  for _, s in ipairs(rex.call("session.list").sessions or {}) do
    if s.session_id == session_id then label = s.label end
  end
  if not label then return nil end
  local projects, failure = bork_projects(bork)
  if failure then return nil, nil, failure end
  -- Several projects can match (`foo-` and `foo-bar-`), so a failed
  -- listing only counts when no other project has the card.
  local listing_failure
  for _, project in ipairs(projects) do
    local prefix = project.name .. "-"
    -- Only list the projects the session's name points at.
    if label:sub(1, #prefix) == prefix then
      local listed = rex.exec({ bork, "issue", "list", "--json" }, { cwd = project.path })
      if listed and listed.ok then
        for _, issue in ipairs(rex.json.decode(listed.stdout) or {}) do
          if label == prefix .. issue.id:lower() then
            return issue, project
          end
        end
      else
        listing_failure = listing_failure or bork_failure(listed)
      end
    end
  end
  return nil, nil, listing_failure
end

rex.action{
  name  = "bork_card",
  title = "bork Card Actions…",
  run   = function(ctx, args)
    local bork = bork_exe()
    local card, project, failure = bork_card_of(bork, ctx.session_id)
    if failure then
      bork_notice("Cards not listed", failure)
      return
    end
    if not card then
      bork_notice("bork Card Actions", "This session isn't a bork card's agent session")
      return
    end
    local here = card.column:lower():gsub("[^a-z]", "")
    local items = {}
    for _, link in ipairs(card.github_pr_links or {}) do
      table.insert(items, { id = "pr:" .. link.number, title = "Open PR #" .. link.number, icon = "link" })
    end
    for _, column in ipairs(bork_columns()) do
      if column.key:gsub("[^a-z]", "") ~= here then
        table.insert(items, { id = "move:" .. column.key, title = "Move to " .. column.title })
      end
    end
    local choice = rex.ui.pick{ title = card.id .. " " .. card.title, items = items }
    if not choice then return end
    local kind, value = choice:match("^(%a+):(.+)$")
    if kind == "move" then
      local moved = rex.exec({ bork, "issue", "move", card.id, "--to", value }, { cwd = project.path })
      if not (moved and moved.ok) then
        bork_notice("Card not moved", bork_failure(moved))
      end
    elseif kind == "pr" then
      local url = rex.exec({ "gh", "pr", "view", value, "--json", "url", "-q", ".url" }, { cwd = project.path .. "/main" })
      if url and url.ok then
        rex.client.queue("client.url.open", { url = (url.stdout:gsub("%s+$", "")) })
      else
        bork_notice("PR not opened", bork_failure(url))
      end
    end
  end,
}
