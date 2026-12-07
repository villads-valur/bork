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
