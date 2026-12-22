-- rexkit: Standard Rex init.lua plugin integration.
-- Usage in ~/.config/rex/init.lua:
--   require("rexkit").setup({
--     preview = { mode = "split" },
--     opener = { folder = "finder", editor = "cursor", markdown = "preview" },
--     keys = {
--       open_picker = "shift+cmd+o",
--       mermaid_preview = "shift+cmd+m",
--       hub_picker = "shift+cmd+k",
--       hub_dashboard = "alt+shift+cmd+k",
--     },
--   })

local M = {}

local DEFAULT_KEYS = {
  open_picker = "shift+cmd+o",
  mermaid_preview = "shift+cmd+m",
  hub_picker = "shift+cmd+k",
  hub_dashboard = "alt+shift+cmd+k",
}

local function shell_quote(s)
  return "'" .. tostring(s):gsub("'", "'\\''") .. "'"
end

local function resolve_bin(opts)
  if opts and opts.bin and opts.bin ~= "" then
    return opts.bin
  end
  local home = os.getenv("HOME")
  if home then
    local local_bin = home .. "/.local/bin/rexkit"
    local f = io.open(local_bin, "r")
    if f then
      f:close()
      return local_bin
    end
  end
  return "rexkit"
end

local function env_prefix(opts)
  local pairs_list = {}
  local preview = type(opts.preview) == "table" and opts.preview or {}
  local opener = type(opts.opener) == "table" and opts.opener or {}
  if preview.mode and preview.mode ~= "" then
    table.insert(pairs_list, "REXKIT_PREVIEW_MODE=" .. shell_quote(preview.mode))
  end
  if opener.folder and opener.folder ~= "" then
    table.insert(pairs_list, "REXKIT_OPENER_FOLDER=" .. shell_quote(opener.folder))
  end
  if opener.editor and opener.editor ~= "" then
    table.insert(pairs_list, "REXKIT_OPENER_EDITOR=" .. shell_quote(opener.editor))
  end
  if opener.markdown and opener.markdown ~= "" then
    table.insert(pairs_list, "REXKIT_OPENER_MARKDOWN=" .. shell_quote(opener.markdown))
  end
  if #pairs_list == 0 then
    return ""
  end
  return "env " .. table.concat(pairs_list, " ") .. " "
end

local function join_shell_args(bin, argv, opts)
  local parts = { shell_quote(bin) }
  for _, a in ipairs(argv) do
    table.insert(parts, shell_quote(a))
  end
  return env_prefix(opts) .. table.concat(parts, " ")
end

local function exec_capture(cmd)
  local handle = io.popen(cmd .. " 2>/dev/null", "r")
  if not handle then
    return nil, "failed to run command"
  end
  local out = handle:read("*a")
  local ok = handle:close()
  if not ok then
    return nil, out
  end
  return out, nil
end

local function exec_detached(bin, argv, opts)
  local cmd = join_shell_args(bin, argv, opts)
  if type(rex) == "table" and type(rex.exec) == "table" and type(rex.exec.start) == "function" then
    local ok = pcall(rex.exec.start, { "/bin/sh", "-c", cmd .. " >/dev/null 2>&1 &" })
    if ok then
      return
    end
  end
  os.execute(cmd .. " >/dev/null 2>&1 &")
end

local function decode_json(raw)
  if not raw or raw == "" then
    return nil
  end
  if type(rex) == "table" and type(rex.json) == "table" and type(rex.json.decode) == "function" then
    local ok, val = pcall(rex.json.decode, raw)
    if ok then
      return val
    end
  end
  return nil
end

local function log_msg(msg)
  if type(rex) == "table" and type(rex.log) == "function" then
    pcall(rex.log, msg)
  end
end

local function scope_args_list(ctx)
  local args = {}
  local session_id = (type(ctx) == "table" and (ctx.session_id or (ctx.session and ctx.session.id)))
    or os.getenv("REX_SESSION")
  local block_id = (type(ctx) == "table" and (ctx.block_id or (ctx.block and ctx.block.id)))
    or os.getenv("REX_BLOCK")
  if session_id and session_id ~= "" then
    table.insert(args, "--session")
    table.insert(args, tostring(session_id))
  end
  if block_id and block_id ~= "" then
    table.insert(args, "--block")
    table.insert(args, tostring(block_id))
  end
  return args
end

local function preview_mode_args(opts)
  local preview = type(opts.preview) == "table" and opts.preview or {}
  if preview.mode and preview.mode ~= "" then
    return { "--mode", tostring(preview.mode) }
  end
  return {}
end

local function picked_id(result)
  if type(result) == "string" then
    return result
  end
  if type(result) == "table" then
    return result.id
  end
  return nil
end

local function open_picker(bin, opts, ctx)
  local scope = scope_args_list(ctx)
  local scan_argv = { "scan" }
  for _, a in ipairs(scope) do
    table.insert(scan_argv, a)
  end
  table.insert(scan_argv, "--json")

  local raw = exec_capture(join_shell_args(bin, scan_argv, opts))
  local items = decode_json(raw)
  if type(items) ~= "table" or #items == 0 then
    log_msg("rexkit: 当前屏幕未识别到可打开的路径")
    return
  end

  local choices = {}
  local by_id = {}
  for i, item in ipairs(items) do
    local id = tostring(i)
    local target = item.raw or item.path or ""
    local title = item.display or target
    local kind = item.kind or "file"
    local detail = item.path or ""
    if item.line then
      detail = detail .. ":" .. tostring(item.line)
      if item.column then
        detail = detail .. ":" .. tostring(item.column)
      end
    end
    by_id[id] = target
    table.insert(choices, {
      id = id,
      title = title,
      subtitle = kind,
      detail = detail,
    })
  end

  local selected = nil
  if type(rex) == "table" and type(rex.ui) == "table" and type(rex.ui.pick) == "function" then
    selected = rex.ui.pick({
      title = "RexKit: 打开路径",
      placeholder = "输入路径关键字过滤...",
      items = choices,
    })
  else
    selected = choices[1]
  end

  local id = picked_id(selected)
  local target = id and by_id[id]
  if target and target ~= "" then
    local open_argv = { "open", target }
    for _, a in ipairs(scope) do
      table.insert(open_argv, a)
    end
    exec_detached(bin, open_argv, opts)
  end
end

local function mermaid_preview(bin, opts, ctx)
  local scope = scope_args_list(ctx)
  local list_argv = { "view", "mermaid", "--from-screen", "--list" }
  for _, a in ipairs(scope) do
    table.insert(list_argv, a)
  end
  table.insert(list_argv, "--json")

  local raw = exec_capture(join_shell_args(bin, list_argv, opts))
  local blocks = decode_json(raw)
  if type(blocks) ~= "table" or #blocks == 0 then
    log_msg("rexkit: 当前屏幕未发现 Mermaid 代码块")
    return
  end

  local chosen_idx = 0
  if #blocks > 1 and type(rex) == "table" and type(rex.ui) == "table" and type(rex.ui.pick) == "function" then
    local choices = {}
    for i, blk in ipairs(blocks) do
      local first_line = ""
      if type(blk) == "string" then
        first_line = blk:match("^[^\r\n]+") or ("Mermaid #" .. tostring(i))
      elseif type(blk) == "table" then
        first_line = blk.title or blk.first_line or ("Mermaid #" .. tostring(i))
      end
      table.insert(choices, {
        id = tostring(i - 1),
        title = string.format("#%d %s", i, first_line),
        subtitle = "mermaid",
      })
    end
    local selected = rex.ui.pick({
      title = "RexKit: 选择 Mermaid 代码块",
      placeholder = "选择要渲染的图表...",
      items = choices,
    })
    local id = picked_id(selected)
    if not id then
      return
    end
    chosen_idx = tonumber(id) or 0
  end

  local view_argv = { "view", "mermaid", "--from-screen", "--index", tostring(chosen_idx) }
  for _, a in ipairs(preview_mode_args(opts)) do
    table.insert(view_argv, a)
  end
  for _, a in ipairs(scope) do
    table.insert(view_argv, a)
  end
  exec_detached(bin, view_argv, opts)
end

local function hub_picker(bin, opts, _ctx)
  local raw = exec_capture(join_shell_args(bin, { "hub", "ls", "--json" }, opts))
  local resp = decode_json(raw)
  local convs = resp
  if type(resp) == "table" and type(resp.conversations) == "table" then
    convs = resp.conversations
  end
  if type(convs) ~= "table" or #convs == 0 then
    log_msg("rexkit: 未发现活跃对话")
    return
  end

  local choices = {}
  local by_id = {}
  for i, c in ipairs(convs) do
    local id = tostring(i)
    local label = c.label or c.window_label or c.block_label or c.block_id or "unknown"
    local engine = c.engine or "shell"
    local state = c.state or "idle"
    local detail = c.cwd or ""
    if c.git_branch and c.git_branch ~= "" then
      detail = c.git_branch .. "  " .. detail
    end
    by_id[id] = {
      target = c.block_id or label,
      session_id = c.session_id,
    }
    table.insert(choices, {
      id = id,
      title = label,
      subtitle = string.format("%s · %s", engine, state),
      detail = detail,
    })
  end

  if type(rex) == "table" and type(rex.ui) == "table" and type(rex.ui.pick) == "function" then
    local selected = rex.ui.pick({
      title = "RexKit Hub: 切换对话",
      placeholder = "按名称、引擎或状态搜索对话...",
      items = choices,
    })
    local id = picked_id(selected)
    local hit = id and by_id[id]
    if hit and hit.target and hit.target ~= "" then
      local focus_argv = { "hub", "focus", hit.target }
      if hit.session_id and hit.session_id ~= "" then
        table.insert(focus_argv, "--session")
        table.insert(focus_argv, hit.session_id)
      end
      exec_detached(bin, focus_argv, opts)
    end
  end
end

local function hub_dashboard(bin, opts, ctx)
  local scope = scope_args_list(ctx)
  local argv = { "hub", "dashboard" }
  for _, a in ipairs(preview_mode_args(opts)) do
    table.insert(argv, a)
  end
  for _, a in ipairs(scope) do
    table.insert(argv, a)
  end
  exec_detached(bin, argv, opts)
end

local function companion_pid_path()
  local data_dir = os.getenv("REXKIT_DATA_DIR")
  if data_dir and data_dir ~= "" then
    return data_dir .. "/companion.pid"
  end
  local home = os.getenv("HOME") or "."
  return home .. "/Library/Application Support/rexkit/companion.pid"
end

local function toggle_companion(bin, opts)
  local pid_file = companion_pid_path()
  local dir = pid_file:match("^(.*)/[^/]+$") or "."
  local start_cmd = join_shell_args(bin, { "companion" }, opts)
  local script = table.concat({
    "mkdir -p " .. shell_quote(dir),
    "PID_FILE=" .. shell_quote(pid_file),
    "if [ -f \"$PID_FILE\" ]; then",
    "  PID=$(cat \"$PID_FILE\" 2>/dev/null)",
    "  if [ -n \"$PID\" ] && kill -0 \"$PID\" 2>/dev/null; then",
    "    kill \"$PID\" 2>/dev/null || true",
    "    rm -f \"$PID_FILE\"",
    "    echo stopped",
    "    exit 0",
    "  fi",
    "  rm -f \"$PID_FILE\"",
    "fi",
    "nohup " .. start_cmd .. " >/dev/null 2>&1 </dev/null &",
    "echo $! > \"$PID_FILE\"",
    "echo started",
  }, "\n")

  local state = exec_capture("/bin/sh -c " .. shell_quote(script))
  if state and state:match("stopped") then
    log_msg("rexkit: Cmd+Click Helper 已停止")
  else
    log_msg("rexkit: Cmd+Click Helper 已启动")
  end
end

function M.setup(opts)
  opts = opts or {}
  local bin = resolve_bin(opts)
  local keys = {}
  for k, v in pairs(DEFAULT_KEYS) do
    keys[k] = v
  end
  if type(opts.keys) == "table" then
    for k, v in pairs(opts.keys) do
      keys[k] = v
    end
  end

  if type(rex) == "table" and type(rex.action) == "function" then
    rex.action({
      name = "rexkit_open_picker",
      title = "RexKit: 扫描并打开路径",
      run = function(ctx)
        open_picker(bin, opts, ctx)
      end,
    })
    rex.action({
      name = "rexkit_mermaid_preview",
      title = "RexKit: 预览当前屏 Mermaid 图表",
      run = function(ctx)
        mermaid_preview(bin, opts, ctx)
      end,
    })
    rex.action({
      name = "rexkit_hub_picker",
      title = "RexKit Hub: 切换活跃对话",
      run = function(ctx)
        hub_picker(bin, opts, ctx)
      end,
    })
    rex.action({
      name = "rexkit_hub_dashboard",
      title = "RexKit Hub: 打开实时态势看板",
      run = function(ctx)
        hub_dashboard(bin, opts, ctx)
      end,
    })
    rex.action({
      name = "rexkit_companion_toggle",
      title = "RexKit: Toggle Cmd+Click Helper",
      run = function(_ctx)
        toggle_companion(bin, opts)
      end,
    })
  end

  if type(rex) == "table" and type(rex.bind) == "function" then
    if keys.open_picker and keys.open_picker ~= "" then
      rex.bind(keys.open_picker, "rexkit_open_picker")
    end
    if keys.mermaid_preview and keys.mermaid_preview ~= "" then
      rex.bind(keys.mermaid_preview, "rexkit_mermaid_preview")
    end
    if keys.hub_picker and keys.hub_picker ~= "" then
      rex.bind(keys.hub_picker, "rexkit_hub_picker")
    end
    if keys.hub_dashboard and keys.hub_dashboard ~= "" then
      rex.bind(keys.hub_dashboard, "rexkit_hub_dashboard")
    end
  end

  return M
end

return M
