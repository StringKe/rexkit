-- rexkit: Standard Rex init.lua plugin integration.
-- Uses only Rex native APIs (`rex.exec`, `rex.exec.start`, `rex.action`, `rex.bind`, `rex.ui.pick`, `rex.ui.input`, `rex.json`, `rex.log`).
-- Usage in ~/.config/rex/init.lua:
--   require("rexkit").setup({
--     preview = { mode = "split" },
--     opener = { default_action = "smart", folder = "finder", editor = "cursor", markdown = "preview" },
--     companion = { autostart = true },
--     keys = {
--       open_picker = "shift+cmd+o",
--       mermaid_preview = "shift+cmd+m",
--       hub_picker = "shift+cmd+k",
--       hub_dashboard = "alt+shift+cmd+k",
--       history_search = "shift+cmd+h",
--       diff_review = "shift+cmd+d",
--     },
--   })

local M = {}

local DEFAULT_KEYS = {
  open_picker = "shift+cmd+o",
  mermaid_preview = "shift+cmd+m",
  hub_picker = "shift+cmd+k",
  hub_dashboard = "alt+shift+cmd+k",
  history_search = "shift+cmd+h",
  diff_review = "shift+cmd+d",
}

local TRIAGE_LABELS = {
  needs_you = "需我处理",
  working = "运行中",
  done = "已完成",
  idle = "空闲",
}

local function resolve_bin(opts)
  if opts and opts.bin and opts.bin ~= "" then
    return opts.bin
  end
  local home = os.getenv("HOME")
  if home and home ~= "" then
    local local_bin = home .. "/.local/bin/rexkit"
    local ok, f = pcall(io.open, local_bin, "r")
    if ok and f then
      f:close()
      return local_bin
    end
  end
  return "rexkit"
end

local function build_env(opts)
  local env = {}
  local has_any = false
  local preview = type(opts.preview) == "table" and opts.preview or {}
  local opener = type(opts.opener) == "table" and opts.opener or {}
  if preview.mode and preview.mode ~= "" then
    env.REXKIT_PREVIEW_MODE = tostring(preview.mode)
    has_any = true
  end
  if opener.default_action and opener.default_action ~= "" then
    env.REXKIT_OPENER_DEFAULT_ACTION = tostring(opener.default_action)
    has_any = true
  end
  if opener.folder and opener.folder ~= "" then
    env.REXKIT_OPENER_FOLDER = tostring(opener.folder)
    has_any = true
  end
  if opener.folder_alt and opener.folder_alt ~= "" then
    env.REXKIT_OPENER_FOLDER_ALT = tostring(opener.folder_alt)
    has_any = true
  end
  if opener.editor and opener.editor ~= "" then
    env.REXKIT_OPENER_EDITOR = tostring(opener.editor)
    has_any = true
  end
  if opener.editor_bin and opener.editor_bin ~= "" then
    env.REXKIT_OPENER_EDITOR_BIN = tostring(opener.editor_bin)
    has_any = true
  end
  if opener.editor_app and opener.editor_app ~= "" then
    env.REXKIT_OPENER_EDITOR_APP = tostring(opener.editor_app)
    has_any = true
  end
  if opener.markdown and opener.markdown ~= "" then
    env.REXKIT_OPENER_MARKDOWN = tostring(opener.markdown)
    has_any = true
  end
  if opener.editor_reuse_window ~= nil then
    env.REXKIT_OPENER_EDITOR_REUSE_WINDOW = tostring(opener.editor_reuse_window)
    has_any = true
  end
  if not has_any then
    return nil
  end
  return env
end

local function build_argv(bin, args)
  local argv = { bin }
  for _, a in ipairs(args) do
    table.insert(argv, tostring(a))
  end
  return argv
end

local function exec_capture(bin, args, opts)
  if type(rex) ~= "table" or type(rex.exec) ~= "table" then
    return nil, "rex.exec is unavailable"
  end
  local exec_opts = { timeout = 15 }
  local env = build_env(opts)
  if env then
    exec_opts.env = env
  end
  local ok, res = pcall(rex.exec, build_argv(bin, args), exec_opts)
  if not ok then
    return nil, tostring(res)
  end
  if type(res) ~= "table" or not res.ok then
    return nil, (type(res) == "table" and res.stderr) or "command failed"
  end
  return res.stdout or "", nil
end

local function exec_detached(bin, args, opts)
  if type(rex) ~= "table" or type(rex.exec) ~= "table" or type(rex.exec.start) ~= "function" then
    return false
  end
  local start_opts = { detach = true }
  local env = build_env(opts)
  if env then
    start_opts.env = env
  end
  local ok = pcall(rex.exec.start, build_argv(bin, args), start_opts)
  return ok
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
  local scan_args = { "scan" }
  for _, a in ipairs(scope) do
    table.insert(scan_args, a)
  end
  table.insert(scan_args, "--json")

  local raw = exec_capture(bin, scan_args, opts)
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
    local open_args = { "open", target }
    for _, a in ipairs(scope) do
      table.insert(open_args, a)
    end
    exec_detached(bin, open_args, opts)
  end
end

local function mermaid_preview(bin, opts, ctx)
  local scope = scope_args_list(ctx)
  local list_args = { "view", "mermaid", "--from-screen", "--list" }
  for _, a in ipairs(scope) do
    table.insert(list_args, a)
  end
  table.insert(list_args, "--json")

  local raw = exec_capture(bin, list_args, opts)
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

  local view_args = { "view", "mermaid", "--from-screen", "--index", tostring(chosen_idx) }
  for _, a in ipairs(preview_mode_args(opts)) do
    table.insert(view_args, a)
  end
  for _, a in ipairs(scope) do
    table.insert(view_args, a)
  end
  exec_detached(bin, view_args, opts)
end

local function hub_picker(bin, opts, _ctx)
  local raw = exec_capture(bin, { "hub", "ls", "--json" }, opts)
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
    local triage = TRIAGE_LABELS[c.triage] or c.state or "idle"
    local detail = c.cwd or ""
    if c.git_branch and c.git_branch ~= "" then
      detail = "(" .. c.git_branch .. ") " .. detail
    end
    if type(c.checkpoint) == "table" and c.checkpoint.comment and c.checkpoint.comment ~= "" then
      detail = c.checkpoint.comment .. " · " .. detail
    elseif c.task_note and c.task_note ~= "" then
      detail = c.task_note .. " · " .. detail
    end
    by_id[id] = {
      target = c.block_id or label,
      session_id = c.session_id,
    }
    table.insert(choices, {
      id = id,
      title = label,
      subtitle = string.format("%s · %s", triage, engine),
      detail = detail,
    })
  end

  if type(rex) == "table" and type(rex.ui) == "table" and type(rex.ui.pick) == "function" then
    local selected = rex.ui.pick({
      title = "RexKit Hub: 切换对话",
      placeholder = "按名称、引擎、分支或状态搜索...",
      items = choices,
    })
    local id = picked_id(selected)
    local hit = id and by_id[id]
    if hit and hit.target and hit.target ~= "" then
      local focus_args = { "hub", "focus", hit.target }
      if hit.session_id and hit.session_id ~= "" then
        table.insert(focus_args, "--session")
        table.insert(focus_args, hit.session_id)
      end
      exec_detached(bin, focus_args, opts)
    end
  end
end

local function hub_dashboard(bin, opts, ctx)
  local scope = scope_args_list(ctx)
  local args = { "hub", "dashboard" }
  for _, a in ipairs(preview_mode_args(opts)) do
    table.insert(args, a)
  end
  for _, a in ipairs(scope) do
    table.insert(args, a)
  end
  exec_detached(bin, args, opts)
end

local function history_search(bin, opts, ctx)
  local query = ""
  if type(rex) == "table" and type(rex.ui) == "table" and type(rex.ui.input) == "function" then
    local res = rex.ui.input({
      title = "RexKit Hub: 搜索历史对话",
      placeholder = "输入全文检索关键词（留空浏览最近会话）...",
    })
    if res == nil then
      return
    end
    if type(res) == "table" then
      query = tostring(res.value or "")
    else
      query = tostring(res)
    end
  end

  local search_args = { "hub", "search" }
  if query ~= "" then
    table.insert(search_args, query)
  end
  table.insert(search_args, "--limit")
  table.insert(search_args, "30")
  table.insert(search_args, "--json")

  local raw = exec_capture(bin, search_args, opts)
  local resp = decode_json(raw)
  local results = type(resp) == "table" and resp.results or nil
  if type(results) ~= "table" or #results == 0 then
    log_msg("rexkit: 未找到匹配的历史会话")
    return
  end

  local choices = {}
  local by_id = {}
  for i, item in ipairs(results) do
    local id = tostring(i)
    local prompt = (item.first_prompt and item.first_prompt ~= "") and item.first_prompt or item.session_id
    prompt = tostring(prompt):gsub("[\r\n]+", " ")
    if #prompt > 80 then
      prompt = prompt:sub(1, 80) .. "..."
    end
    local subtitle = string.format("%s · %s", item.engine or "agent", item.updated_at or "")
    local detail = item.cwd or ""
    if item.branch and item.branch ~= "" then
      detail = "(" .. item.branch .. ") " .. detail
    end
    by_id[id] = item.session_id
    table.insert(choices, {
      id = id,
      title = prompt,
      subtitle = subtitle,
      detail = detail,
    })
  end

  if type(rex) == "table" and type(rex.ui) == "table" and type(rex.ui.pick) == "function" then
    local selected = rex.ui.pick({
      title = "RexKit Hub: 选择历史会话一键恢复",
      placeholder = "回车将在 Rex 中按原目录恢复该会话...",
      items = choices,
    })
    local id = picked_id(selected)
    local sid = id and by_id[id]
    if sid and sid ~= "" then
      local resume_args = { "hub", "resume", sid }
      local session_id = (type(ctx) == "table" and (ctx.session_id or (ctx.session and ctx.session.id)))
        or os.getenv("REX_SESSION")
      if session_id and session_id ~= "" then
        table.insert(resume_args, "--session")
        table.insert(resume_args, tostring(session_id))
      end
      exec_detached(bin, resume_args, opts)
    end
  end
end

local function diff_review(bin, opts, ctx)
  local scope = scope_args_list(ctx)
  local args = { "hub", "diff" }
  for _, a in ipairs(scope) do
    table.insert(args, a)
  end
  exec_detached(bin, args, opts)
end

local function toggle_companion(bin, opts)
  local raw, err = exec_capture(bin, { "companion", "--toggle", "--json" }, opts)
  if not raw then
    log_msg("rexkit: 切换 Cmd+Click Helper 失败: " .. tostring(err))
    return
  end
  local status = decode_json(raw)
  if type(status) == "table" and status.running then
    log_msg("rexkit: Cmd+Click Helper 已启动 (pid=" .. tostring(status.pid or "?") .. ")")
  else
    log_msg("rexkit: Cmd+Click Helper 已停止")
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

  local companion_opts = type(opts.companion) == "table" and opts.companion or {}
  local autostart = companion_opts.autostart
  if autostart == nil then
    autostart = true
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
      name = "rexkit_history_search",
      title = "RexKit Hub: 搜索并恢复历史对话",
      run = function(ctx)
        history_search(bin, opts, ctx)
      end,
    })
    rex.action({
      name = "rexkit_diff_review",
      title = "RexKit Hub: 审阅当前目录 Diff 并批注",
      run = function(ctx)
        diff_review(bin, opts, ctx)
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
    if keys.history_search and keys.history_search ~= "" then
      rex.bind(keys.history_search, "rexkit_history_search")
    end
    if keys.diff_review and keys.diff_review ~= "" then
      rex.bind(keys.diff_review, "rexkit_diff_review")
    end
  end

  if autostart then
    exec_detached(bin, { "companion", "--ensure" }, opts)
  end

  return M
end

return M
