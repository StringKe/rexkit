# rexkit

`rexkit` 是 Rex 终端的伴侣插件与多 Agent 编排工具集，使用纯 Rust 实现，按 Rex 标准 `init.lua` 方式接入，不强装后台守护进程，也不强制维护额外配置文件。

> **关于 Rex 插件机制的说明**：Rex 1.1.0-preview.1 的 `rex.plugin` 尚未公开第三方自定义 block 的 wire protocol，且客户端界面目前仅原生渲染 `terminal` block。因此 `rexkit` 遵循 Rex 官方支持的第三方扩展路径：通过 `~/.config/rex/init.lua` 的 `rex.action` / `rex.bind` / `rex.ui.pick` / `rex.ui.input` 接入操作与配置，并通过官方 `session.new_split` / `session.new_layer` API 在 Rex 窗格内嵌渲染 Markdown、Mermaid（Kitty Graphics Protocol）、四态分诊看板与彩色 Diff。

## 核心能力

### 可选调度台

本机 `config.toml` 的 `[hub]` 中启用 `skip_permission_prompts = true` 后，RexKit 新开的 Claude、Codex、Antigravity、OpenCode、Grok 对话和 worker 会带各客户端的免确认参数。Claude 同时使用 `--dangerously-skip-permissions` 和 `--allow-dangerously-skip-permissions`。这不会放行已有窗口的审批框，业务授权和切换保护仍独立核实。

使用 `rexkit hub desk who --json` 核对身份，`board` 查看本人任务。`screen` 是绑定单个终端进程的可交互进度页，按 r 刷新。工作记录在 Hub 的本机 SQLite 库。现有工作用 adopt 接管，新工作先 create 排队。提交验证、业务验收、实际发布与读回分开，换代需候选复述并核对最新变更序号。状态记录不会自动执行外部操作。

先用布局确认本人批准的窗格，再在本机通过 `desk identify` 逐个核对。只把这些结果写入权限为 0600 的 `~/.config/rexkit/scope.json`，在同目录创建 `scope.required` 标记。限制范围后不使用旧的会话缓存，来源不明保持待核。先用独立数据目录、虚构任务和 `--preview` 验证。仅在首次部署用 init，交接后用 seal 取消临时管理权。邮箱读取在启用后不再自动确认。接口 `hub_desk` 与 CLI 共用任务模型，身份绑定与应急恢复限本机 CLI。

### 窗口重启后接续角色

对话用 `--resume` 重开后窗格编号会变，角色自动跟随同一引擎会话。新窗格首次执行 `hub desk` 或其他需要身份的命令时接续，别人用 `hub tell` 发给该角色时也会先接续再投递。任职序号、签收记录、未读邮件和协调中的 Run 保持不变，变更记录里写一条 `rebind`。

接续要求旧进程已退出、旧窗格没有别的 AI、没有第二个在线窗格打开同一会话，且新窗格不是分叉会话。条件不满足时 `who` 的 `rebind_error` 写明原因。手动处理：

- 本人窗格执行 `rexkit hub desk rebind`，重试并显示原因。
- 调度台执行 `rexkit hub desk rebind --data '{"name":"角色"}'`，查找打开同一会话的新窗格。
- 没有会话 ID 可核对时，由调度台指定窗格：`rexkit hub desk rebind --data '{"name":"角色","target":"新窗格","epoch":1,"safe":true,"proof":"旧窗已关闭"}'`。任职序号加一，新窗格需重新 `ack`。

### 纳管范围文件出错时

`scope.json` 逐条校验。坏条目只影响它自己的窗格，错误信息给出 `allow` 下标、窗格、字段和原因。上一有效版本里有同一窗格的条目时沿用它，否则该窗格按未纳管处理。整份文件无法解析或被误删时，回退到上一有效版本。同一窗格或会话重复声明时以后写的为准。每次访问仍核对进程号、启动时间和会话。

有效版本自动存入同目录 `scope.history/`，保留最近 20 份。`rexkit hub scope check` 查看问题和可回退版本，`rexkit hub scope repair` 把当前生效的内容写回，原文件另存为 `broken-*.json`，可先加 `--preview`。

### 新窗口的目录信任

`[hub] skip_permission_prompts = true` 时，`hub spawn`、`hub worker start`、`hub resume` 和 `hub restart` 启动前会为 Claude、Codex、Antigravity 写入工作目录信任，新窗口不再停在信任提示。Claude 的信任不会从上级目录延伸到其中的 git 仓库，主目录的信任也不保存。

恢复已有会话用 `rexkit hub spawn 标签 --cwd 目录 --resume 会话ID`。直接用 `rex window new` 启动时，先执行 `rexkit hub trust 目录`。

- **万能路径打开（Opener）**：支持 `/abs`、`~/path`、`./path`、`./path.`、`../path`、裸相对路径、`file://`、`git diff` 的 `a/` `b/` 前缀，以及 `:line:col`、`(line,col)`、`#L10-L20`、`#heading` 等后缀。自动按 `foreground cwd -> child cwd -> ancestors -> pwd -> git root` 逐级校验真实文件；目录进 Finder，可执行二进制（Mach-O / ELF）用 `open -R` 安全定位，非代码/纯文本文件（`.xlsx`、`.docx`、`.zip`、图片等）一律走系统默认 `open`，代码与纯文本文件定位到 Cursor/Code/Zed 行列号（VS Code / Cursor / Windsurf / Antigravity 默认加 `-r` 复用窗口，可用 `editor_reuse_window = false` 或 `editor_args` 覆盖），Markdown 默认右侧分屏内嵌预览。
- **SSH 远端会话透明打开**：Rex 窗格前台为 `ssh <host>` 时，`Cmd+Click` 远端绝对路径会自动识别主机（也可用 `[remote.remote_hosts]` 路径前缀映射）：代码文件通过 Remote-SSH 打开并定位行列（Cursor / VS Code / Windsurf / Antigravity / Zed，复用窗口），`.xlsx` / `.pdf` / 图片等非代码文件与 `.md` 预览经本机 SSH `ControlMaster` 拉取到 `/tmp/rexkit-remote/<host>/...` 后用系统 `open` 或原生预览打开，过期缓存自动清理。无法识别远端会话时保持原有本地行为。
- **Rex 内嵌与独立窗口双模预览（Preview）**：
  - **默认 Rex 右侧分屏内嵌（`split`）**与**窗内浮层（`float`）**：直接在 Rex 窗格内渲染富文本 Markdown（分级标题、Unicode 框线对齐表格、代码块、TOC、热重载、内嵌 Mermaid）、通过 Kitty Graphics Protocol 绘制高清 Mermaid 图、运行四态分诊 Hub 看板 TUI（含内置历史检索与 Diff 审阅）；按 `q`/`Esc` 自动关闭分屏，按 `w` 一键弹出独立 `WKWebView` 窗口。
  - **独立原生窗口（`window`）**：基于 `tao` + `wry`（macOS `WKWebView`）的单例多 Tab 窗口，离线嵌入全部前端资产，支持 Markdown/Mermaid SVG & PNG 导出、四态分诊看板、历史会话检索/Resume 与 **AI Diff 行级批注一键批量回传**。
- **标准 `init.lua` 自动保活的 `Cmd+Click` 伴侣（Companion）**：基于 macOS Accessibility（`AXRangeForPosition` / `AXBoundsForRange`）与 `CGEventTap`，按住 `Cmd` 悬停在有效路径或 Mermaid 围栏块上显示下划线与提示标签，点击即打开；标准 `http(s)://` 透传给 Rex 原生。默认由 `init.lua` 的 `setup()` 带文件锁幂等拉起（零 LaunchAgent 魔法），并可通过命令面板 `RexKit: Toggle Cmd+Click Helper` 一键启停。
- **Orca 级跨引擎编排与工作空间控制（Hub v2）**：全部持久化在本地 SQLite（`hub.db`，内置 FTS5）：
  - **Run / Task DAG / Dispatch / Mailbox / Ask & Decision Gate**：支持依赖自动解锁、完成权威校验（`task_id` + `dispatch_id`）、Worker 释放后输出归档仍可读（`worker release` / `worker read`）、FIFO 持久化邮箱与群发地址（`@all`/`@idle`/`@claude`/`@codex`/`@agy`/`@worktree:<path>`）、阻塞提问与首次决议锁定 Gate。
  - **Worktree 隔离与 Checkpoints**：`hub wt create/list/clean` 自动支持 `.worktreeinclude` 拷贝与共享目录软链；`hub checkpoint` 让 Agent 主动上报结构化进度与卡片状态（`todo|in-progress|in-review|completed`）。
  - **四态分诊看板**：按 **需我处理（Needs You）→ 运行中（Working）→ 已完成（Done）→ 空闲（Idle，默认折叠）** 分组展示，清晰呈现分支、检查点、任务注记、未解 Gate 与新插话。
  - **全引擎历史 FTS5 检索与一键 Resume**：增量索引本地 Claude / Codex / Antigravity / OpenCode 历史会话，`hub search` 秒级全文搜索，`hub resume` 直接按原目录在 Rex 恢复会话。
  - **AI Diff 行级批注审阅**：`hub diff` 审阅相对基准分支的改动，在单行或多行留批注，一键批量打包发回目标 Agent 修订。
  - **三层安全审批引擎（Approvals）**：自动从卡住的确认框提取完整待执行命令，按「硬黑名单拦截（`high_risk_blocked`）> 静态白名单只读/测试命令校验（`safe_whitelist`）> 人工/总控审阅（`needs_review`）」分级评估，支持 `hub approvals`、`hub approve`、`hub deny`（取消并附替代建议）与 SQLite 审计日志 `hub approval-log`（默认关闭自动放行与总控审批，按需显式开启）。
- **统一 MCP Server**：通过 `rexkit mcp` 向所有 Agent 暴露 54 个标准 stdio JSON-RPC 2.0 MCP 工具。

## 快速开始

### 构建

```bash
cargo build --release
```

### 标准接入（4 步透明操作）

先预览计划（不修改任何文件）：

```bash
./target/release/rexkit install
```

执行标准接入：

```bash
./target/release/rexkit install --apply
```

`--apply` 只执行以下 4 步，不向 `~/Library/LaunchAgents/` 写入任何后台守护进程：

1. 将当前二进制软链到 `~/.local/bin/rexkit`
2. 写入 `~/.config/rex/rexkit/init.lua`，在 `~/.config/rex/init.lua` 幂等追加 `require("rexkit").setup()` 并执行 `rex config reload`
3. 注册本地 Magpie MCP：`magpie library mcp add rexkit ~/.local/bin/rexkit mcp --local`
4. 安装 `skills/rexkit/SKILL.md` 到 `~/.agents/skills/rexkit/SKILL.md`

### 在 `~/.config/rex/init.lua` 中自定义选项

所有常用选项均可直接在 Rex 的 `~/.config/rex/init.lua` 里配置，无需单独维护 `config.toml`：

```lua
require("rexkit").setup({
  bin = "rexkit",
  preview = {
    mode = "split", -- "split" | "float" | "window"
  },
  opener = {
    default_action = "smart", -- "smart"（按类型分流）| "editor"（目录/Markdown/代码/文本全部默认用编辑器打开；Cmd+Option+Click 切回次级动作）
    folder = "finder",        -- "finder" | "editor" | "cursor" | "code" | "zed" | "rex_tab" | "open"
    folder_alt = "rex_tab",   -- Cmd+Option+Click 点击目录时的次级动作
    editor = "cursor",        -- 内置: "cursor" | "code" | "zed" | "windsurf" | "antigravity" | "subl" | "open"，或任意自定义命令/App 名
    -- editor_reuse_window = true, -- VS Code 系默认 -r 复用窗口；false 时仅 -g
    -- editor_bin = "/usr/local/bin/webstorm",
    -- editor_app = "WebStorm",
    markdown = "preview",     -- "preview" | "editor" | "open"
  },
  companion = {
    autostart = true, -- 加载 init.lua 时幂等确保 Cmd+Click 伴侣运行（设为 false 可关闭）
  },
  keys = {
    open_picker = "shift+cmd+o",
    mermaid_preview = "shift+cmd+m",
    hub_picker = "shift+cmd+k",
    hub_dashboard = "alt+shift+cmd+k",
    history_search = "shift+cmd+h",
    diff_review = "shift+cmd+d",
  },
})
```

### Rex 内置动作与快捷键

| 动作名 | 命令面板标题 | 默认快捷键 | 说明 |
| --- | --- | --- | --- |
| `rexkit_open_picker` | RexKit: 扫描并打开路径 | `shift+cmd+o` | 扫描当前终端屏幕全部路径并用 `rex.ui.pick` 打开 |
| `rexkit_mermaid_preview` | RexKit: 预览当前屏 Mermaid 图表 | `shift+cmd+m` | 提取当前屏 Mermaid 代码块并在当前窗格旁内嵌预览 |
| `rexkit_hub_picker` | RexKit Hub: 切换活跃对话 | `shift+cmd+k` | 展示四态分诊活跃对话与检查点，选中即跳转焦点 |
| `rexkit_hub_dashboard` | RexKit Hub: 打开实时态势看板 | `alt+shift+cmd+k` | 在当前窗格旁打开四态分诊实时态势看板 |
| `rexkit_history_search` | RexKit Hub: 搜索并恢复历史对话 | `shift+cmd+h` | FTS5 全文搜索跨引擎历史会话并回车一键恢复 |
| `rexkit_diff_review` | RexKit Hub: 审阅当前目录 Diff 并批注 | `shift+cmd+d` | 打开当前目录的 Diff 审阅与行级批注视图 |
| `rexkit_companion_toggle` | RexKit: Toggle Cmd+Click Helper | 命令面板调用 | 按需一键启停物理 `Cmd+Click` 辅助进程 |

### 自检

```bash
rexkit doctor
rexkit doctor --json
```

## 常用 CLI 命令

```bash
# 智能打开路径与双模预览
rexkit open ./Cargo.toml:1
rexkit scan --json
rexkit view md ./README.md                  # 默认 split 右侧分屏
rexkit view md ./README.md --mode float     # Rex 窗内浮层
rexkit view mermaid --from-screen           # Kitty Graphics 内嵌渲染

# Orca 级编排：Run -> Task DAG -> Worker -> Mailbox -> Gate -> Archive
rexkit hub run create --objective "重构认证模块" --json
rexkit hub task create --run <run_id> --title "实现 JWT" --spec "..." --json
rexkit hub task create --run <run_id> --title "补集成测试" --spec "..." --depends-on <task1> --json
rexkit hub worker start --task <task1> --agent claude --worktree new --json
rexkit hub worker done --task <task1> --dispatch <disp_id> --outcome succeeded --body "已完成" --files src/auth.rs
rexkit hub worker release <disp_id>
rexkit hub worker read <disp_id>
rexkit hub mail send --to @claude --subject "同步" --body "先拉主干"
rexkit hub mail check --run <run_id> --json
rexkit hub ask --run <run_id> --task <task1> --question "选择方案 A 还是 B？" --options A,B
rexkit hub gate resolve <gate_id> --resolution "A"

# Worktree、Checkpoints、全引擎历史 FTS5 搜索与 AI Diff 行级批注
rexkit hub wt create --name feat-auth --from origin/main --agent codex --spawn
rexkit hub wt ls --json
rexkit hub checkpoint --comment "已完成 JWT 签发，下一步补测试" --status in-progress
rexkit hub search "JWT refresh" --agent claude --json
rexkit hub resume <session_id>
rexkit hub diff --base origin/main
rexkit hub diff-note add --repo . --file src/main.rs --start 10 --end 18 --comment "补充错误处理"
rexkit hub diff-note send --repo . --target <agent_label>

# 安全审批确认框（查看评级、白名单自动处理、放行/拒绝与审计日志）
rexkit hub approvals --json
rexkit hub approvals --auto --json
rexkit hub approve <target> --reason "只读检查命令，已核验安全"
rexkit hub deny <target> --reason "请改用标准 POSIX 管道拆分命令，避免 zsh 展开语法"
rexkit hub approval-log --limit 20 --json

# 实时看板、基础巡视与 MCP Server
rexkit hub dashboard
rexkit hub ls
rexkit hub patrol --json
rexkit mcp
```

> **减少确认弹窗建议**：通过 Bash 工具执行命令时，避免使用 zsh 专有展开语法（如 `${(f)"$(...)"}`、`(${...})`、多层嵌套 `eval`），优先使用标准 POSIX 管道、`while IFS= read -r` 或拆步执行，可避免触发 Claude Code Bash 解析器的保守确认弹窗。
