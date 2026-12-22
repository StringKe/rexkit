# rexkit

`rexkit` 是 Rex 终端的统一伴侣工具，使用纯 Rust 实现，整合了智能路径打开、`Cmd+Click` 悬停伴侣、原生 Markdown/Mermaid 预览窗口、跨引擎 AI 对话管理（Hub）与 MCP Server。

## 核心能力

- **万能路径打开（Opener）**：支持 `/abs`、`~/path`、`./path`、`./path.`、`../path`、裸相对路径、`file://`、`git diff` 的 `a/` `b/` 前缀，以及 `:line:col`、`(line,col)`、`#L10-L20`、`#heading` 等后缀。自动按 `foreground cwd -> child cwd -> ancestors -> pwd -> git root` 逐级校验真实文件，按类型分发到 Finder、Cursor/Code/Zed、Rex 新标签或原生预览窗口。
- **终端 `Cmd+Click` 伴侣（Companion）**：基于 macOS Accessibility（`AXRangeForPosition` / `AXBoundsForRange`）与 `CGEventTap`，按住 `Cmd` 悬停在有效路径或 Mermaid 围栏块上显示精准下划线与提示标签，点击即打开；标准 `http(s)://` 链接透传给 Rex 原生处理。
- **原生预览窗口（Preview）**：基于 `tao` + `wry`（macOS `WKWebView`）的单例多 Tab 原生窗口，全部前端资产离线嵌入二进制。支持 GFM Markdown（TOC、代码高亮、文件热重载、内嵌 Mermaid）、独立 Mermaid 缩放平移与 SVG/PNG 导出，以及 Rex Hub 实时态势看板。
- **跨引擎对话总控（Hub）**：自动发现 Rex Server 上的全部 Session / Window / Block，识别 `claude`、`agy`、`codex`、`opencode`、`shell`，融合 OSC 7501 状态、Git 信息与三引擎结构化日志，提供巡视、按游标抓用户插话、确认框保护投递、标准化派活、分组排序和事件等待。
- **统一 MCP Server 与 Rex Lua 插件**：通过 `rexkit mcp` 向所有 Agent 暴露 17 个标准 MCP 工具；通过 `lua/rexkit/init.lua` 提供快捷键拾取路径、预览 Mermaid、切换对话和打开看板。

## 快速开始

### 构建

```bash
cargo build --release
```

### 安装与自检

先查看安装计划（默认不修改外部文件）：

```bash
./target/release/rexkit install
```

确认无误后执行本地安装（写入配置、链接 `~/.local/bin/rexkit`、安装 Rex Lua 模块并生成 LaunchAgent 配置）：

```bash
./target/release/rexkit install --apply
```

运行全面自检：

```bash
rexkit doctor
rexkit doctor --json
```

注册为 Magpie 本地 MCP Server：

```bash
magpie library mcp add rexkit ~/.local/bin/rexkit mcp --local
```

## 常用命令

```bash
# 智能打开路径（支持 --alt 切换目录备用动作、--dry-run 试运行）
rexkit open ./Cargo.toml:1
rexkit open ~/.config --alt
rexkit open ./README.md --dry-run --json

# 扫描当前 Rex 终端屏幕中的全部有效路径
rexkit scan --json

# 原生预览 Markdown 与 Mermaid
rexkit view md ./README.md
cat notes.md | rexkit view md --stdin --title "临时笔记"
rexkit view mermaid --from-screen

# 启动 macOS Cmd+Click 悬停伴侣（需要辅助功能权限）
rexkit companion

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

# 启动 stdio MCP Server
rexkit mcp
```

## Rex Lua 快捷键

`rexkit install --lua` 会把模块安装到 `~/.config/rex/rexkit/init.lua` 并在 `~/.config/rex/init.lua` 中接入。默认快捷键可在 `setup({ keys = { ... } })` 中覆盖：

| 动作名 | 默认快捷键 | 说明 |
| --- | --- | --- |
| `rexkit_open_picker` | `shift+cmd+o` | 扫描当前终端屏幕全部路径并用 `rex.ui.pick` 模糊打开 |
| `rexkit_mermaid_preview` | `shift+cmd+m` | 提取当前屏 Mermaid 代码块并预览（多块时弹出选择器） |
| `rexkit_hub_picker` | `shift+cmd+k` | 展示全部活跃对话状态，选中即跳转焦点 |
| `rexkit_hub_dashboard` | `alt+shift+cmd+k` | 打开原生 Hub 实时态势看板窗口 |

## 配置文件

默认路径：`~/.config/rexkit/config.toml`（可用环境变量 `REXKIT_CONFIG` 覆盖）。

```toml
[opener]
folder_action = "finder"       # finder | cursor | code | rex_tab | open
folder_alt_action = "rex_tab"
editor = "cursor"              # cursor | code | zed | open
markdown_action = "preview"    # preview | editor | open

[companion]
hover_highlight = true
hover_throttle_ms = 30
intercept_mermaid = true

[preview]
always_on_top = false
width = 1100
height = 780
watch_files = true

[hub]
poll_interval_secs = 15
summary_user_turns = 5
deliver_timeout_secs = 20
```

## MCP 工具一览

`rexkit mcp` 通过 stdio JSON-RPC 2.0 暴露 17 个工具：

- 路径与预览：`open_path`、`preview_markdown`、`preview_mermaid`
- 对话发现与洞察：`hub_list`、`hub_inspect`、`hub_patrol`、`hub_user_interventions`
- 投递与派活：`hub_send`、`hub_dispatch`
- 生命周期与排版：`hub_spawn`、`hub_restart`、`hub_close`、`hub_group`、`hub_ungroup`、`hub_sort_tabs`
- 事件与导航：`hub_wait_events`、`hub_focus`
