# rexkit

`rexkit` 是 Rex 终端的伴侣插件与 CLI/MCP 工具集，使用纯 Rust 实现，按 Rex 标准 `init.lua` 方式接入，不强装后台守护进程，也不强制维护额外配置文件。

> **关于 Rex 插件机制的说明**：Rex 1.1.0-preview.1 的 `rex.plugin` 尚未公开第三方自定义 block 的 wire protocol，且客户端界面目前仅原生渲染 `terminal` block。因此 `rexkit` 遵循 Rex 官方支持的第三方扩展路径：通过 `~/.config/rex/init.lua` 的 `rex.action` / `rex.bind` / `rex.ui.pick` 接入操作与配置，并通过官方 `session.new_split` / `session.new_layer` API 在 Rex 窗格内嵌渲染 Markdown、Mermaid（Kitty Graphics Protocol）与 Hub 态势看板。

## 核心能力

- **万能路径打开（Opener）**：支持 `/abs`、`~/path`、`./path`、`./path.`、`../path`、裸相对路径、`file://`、`git diff` 的 `a/` `b/` 前缀，以及 `:line:col`、`(line,col)`、`#L10-L20`、`#heading` 等后缀。自动按 `foreground cwd -> child cwd -> ancestors -> pwd -> git root` 逐级校验真实文件，按类型分发到 Finder、Cursor/Code/Zed、Rex 新标签或预览视图。
- **Rex 内嵌与独立窗口双模预览（Preview）**：
  - **默认 Rex 右侧分屏内嵌（`split`）**与**窗内浮层（`float`）**：直接在 Rex 窗格内渲染富文本 Markdown（分级标题、Unicode 框线对齐表格、代码块、TOC、热重载、内嵌 Mermaid）、通过 Kitty Graphics Protocol 在终端内绘制高清 Mermaid 图，以及实时 Hub 态势看板 TUI；按 `q`/`Esc` 退出并关闭分屏，按 `w` 一键弹出独立窗口。
  - **独立原生窗口（`window`）**：基于 `tao` + `wry`（macOS `WKWebView`）的单例多 Tab 窗口，全部前端资产离线嵌入二进制，支持 SVG/PNG 导出与缩放平移；不在 Rex 会话内运行时自动回退至此模式。
- **标准 `init.lua` 自动保活的 `Cmd+Click` 伴侣（Companion）**：基于 macOS Accessibility（`AXRangeForPosition` / `AXBoundsForRange`）与 `CGEventTap`，按住 `Cmd` 悬停在有效路径或 Mermaid 围栏块上显示下划线与提示标签，点击即打开（目录进 Finder，可执行二进制 `open -R` 在 Finder 中定位，Markdown 默认右侧分屏内嵌预览，标准 `http(s)://` 透传给 Rex 原生）。默认由 `init.lua` 的 `setup()` 幂等拉起（零 LaunchAgent 魔法），也可通过命令面板 `RexKit: Toggle Cmd+Click Helper` 一键启停。
- **跨引擎对话总控（Hub）**：按需直连 Rex Server 与本地 SQLite，自动发现全部 Session / Window / Block，识别 `claude`、`agy`、`codex`、`opencode`、`shell`，融合 OSC 7501 状态、Git 信息与三引擎结构化日志，提供巡视、按游标抓用户插话、确认框保护投递、标准化派活、分组排序和事件等待。
- **统一 MCP Server**：通过 `rexkit mcp` 向所有 Agent 暴露 18 个标准 stdio JSON-RPC 2.0 MCP 工具。

## 快速开始

### 构建

```bash
cargo build --release
```

### 标准接入（4 步透明操作）

先查看计划（不修改任何文件）：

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
    folder = "finder",    -- "finder" | "cursor" | "code" | "rex_tab" | "open"
    editor = "cursor",    -- "cursor" | "code" | "zed" | "open"
    markdown = "preview", -- "preview" | "editor" | "open"
  },
  companion = {
    autostart = true, -- 加载 init.lua 时幂等确保 Cmd+Click 伴侣运行（设为 false 可关闭）
  },
  keys = {
    open_picker = "shift+cmd+o",
    mermaid_preview = "shift+cmd+m",
    hub_picker = "shift+cmd+k",
    hub_dashboard = "alt+shift+cmd+k",
  },
})
```

如需更细粒度配置（例如 `split_ratio`、`float_bounds`、`hover_throttle_ms`），可选择运行 `rexkit install --config` 生成 `~/.config/rexkit/config.toml`。

### Rex 内置动作与快捷键

| 动作名 | 命令面板标题 | 默认快捷键 | 说明 |
| --- | --- | --- | --- |
| `rexkit_open_picker` | RexKit: 扫描并打开路径 | `shift+cmd+o` | 扫描当前终端屏幕全部路径并用 `rex.ui.pick` 打开 |
| `rexkit_mermaid_preview` | RexKit: 预览当前屏 Mermaid 图表 | `shift+cmd+m` | 提取当前屏 Mermaid 代码块并在当前窗格旁内嵌预览 |
| `rexkit_hub_picker` | RexKit Hub: 切换活跃对话 | `shift+cmd+k` | 展示全部活跃对话状态，选中即跳转焦点 |
| `rexkit_hub_dashboard` | RexKit Hub: 打开实时态势看板 | `alt+shift+cmd+k` | 在当前窗格旁打开 Hub 实时态势看板 |
| `rexkit_companion_toggle` | RexKit: Toggle Cmd+Click Helper | 命令面板调用 | 按需一键启停物理 `Cmd+Click` 辅助进程 |

### 自检

```bash
rexkit doctor
rexkit doctor --json
```

## 常用 CLI 命令

```bash
# 智能打开路径（支持 --alt 切换目录备用动作、--dry-run 试运行）
rexkit open ./Cargo.toml:1
rexkit open ~/.config --alt
rexkit open ./README.md --dry-run --json

# 扫描当前 Rex 终端屏幕中的全部有效路径
rexkit scan --json

# 预览 Markdown 与 Mermaid（默认 split 右侧内嵌，支持 --mode split|float|window）
rexkit view md ./README.md
rexkit view md ./README.md --mode float
rexkit view md ./README.md --mode window
cat notes.md | rexkit view md --stdin --title "临时笔记"
rexkit view mermaid --from-screen
rexkit view mermaid ./arch.mmd --mode split

# 跨引擎对话总控
rexkit hub ls
rexkit hub patrol --json
rexkit hub inspect <target> --depth summary --json
rexkit hub interventions --consumer coordinator --advance --json
rexkit hub tell <target> "请汇报当前进展"
rexkit hub dispatch <target> --task-file ./task.md --swarm
rexkit hub spawn worker-a --cwd ~/Code/my-repo --engine claude
rexkit hub group tab-a tab-b --label "联调组"
rexkit hub wait --targets worker-a --states idle,error --timeout 300
rexkit hub dashboard
rexkit hub dashboard --mode float

# 启动 stdio MCP Server
rexkit mcp
```

## MCP 工具一览

`rexkit mcp` 通过 stdio JSON-RPC 2.0 暴露 18 个工具：

- 路径与预览：`open_path`、`preview_markdown`、`preview_mermaid`、`hub_dashboard`
- 对话发现与洞察：`hub_list`、`hub_inspect`、`hub_patrol`、`hub_user_interventions`
- 投递与派活：`hub_send`、`hub_dispatch`
- 生命周期与排版：`hub_spawn`、`hub_restart`、`hub_close`、`hub_group`、`hub_ungroup`、`hub_sort_tabs`
- 事件与导航：`hub_wait_events`、`hub_focus`
