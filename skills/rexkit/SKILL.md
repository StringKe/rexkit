---
name: rexkit
description: 使用 rexkit 统一打开终端路径、在 Rex 窗格内嵌或独立窗口预览 Markdown/Mermaid/看板，以及跨引擎（Claude Code / Antigravity / Codex）发现、巡视、派活和编排 Rex 对话。
---

# rexkit

`rexkit` 是遵循 Rex 标准 `init.lua` 接入方式的伴侣工具，提供 CLI、MCP Server、按需启停的 macOS `Cmd+Click` 辅助进程、Rex 窗格内嵌与独立窗口双模预览，以及跨引擎对话总控（Hub）。

## 常用能力

### 1. 智能打开路径

支持绝对路径、`~/`、`./`、`../`、裸相对路径、`file://`、`git diff` `a/` `b/` 前缀，以及 `:line:col`、`(line,col)`、`#L10-L20`、`#anchor` 等后缀。目录默认用 Finder 打开，Markdown 默认在当前 Rex 窗格右侧分屏内嵌打开，代码文件默认定位到 Cursor 行列号。

- CLI：`rexkit open <target> [--cwd <dir>] [--session <id>] [--block <id>] [--alt] [--dry-run] [--json]`
- 扫描当前终端屏幕所有路径：`rexkit scan [--session <id>] [--block <id>] [--json]`
- MCP：`open_path`

### 2. Rex 内嵌与独立窗口预览（Markdown / Mermaid / 看板）

默认采用 Rex 右侧分屏内嵌模式（`split`），同时支持窗内浮层（`float`）与独立原生 `WKWebView` 多 Tab 窗口（`window`）。不在 Rex 终端内运行时自动回退到 `window` 模式。

- 预览 Markdown：`rexkit view md <file|--stdin> [--mode split|float|window] [--title <t>] [--anchor <a>] [--pin] [--no-watch]`
- 预览 Mermaid：`rexkit view mermaid [file|--stdin|--from-screen] [--mode split|float|window] [--title <t>] [--pin]`
- 打开 Hub 态势看板：`rexkit hub dashboard [--mode split|float|window] [--session <id>] [--block <id>]`
- 内嵌视图快捷键：`q` / `Esc` 退出并关闭分屏，`w` 一键弹出独立 `WKWebView` 窗口；Markdown 支持 `j`/`k`/滚轮、`t` 切换目录、`m` 渲染内嵌 Mermaid、`e` 打开编辑器；Mermaid 支持 `s` 切换源码；看板支持 `j`/`k` 选择、`Enter` 聚焦对话、`r` 刷新。
- MCP：`preview_markdown`、`preview_mermaid`、`hub_dashboard`（均支持 `mode`、`session`、`block` 参数）

### 3. 跨引擎对话总控（Hub）

自动发现 Rex 上所有 Session / Window / Block，识别 `claude`、`agy`、`codex`、`opencode`、`shell` 引擎，融合 OSC 7501 状态、Git 状态和三引擎结构化会话日志。

| 场景 | CLI | MCP 工具 |
| --- | --- | --- |
| 查看全局活跃对话 | `rexkit hub ls --json` | `hub_list` |
| 按需深看单个对话 | `rexkit hub inspect <target> --depth summary\|recent_turns\|errors\|raw_screen --json` | `hub_inspect` |
| 一键巡视异常、空闲与用户插话 | `rexkit hub patrol --json` | `hub_patrol` |
| 按游标拉取全引擎用户插话 | `rexkit hub interventions --consumer <name> --advance --json` | `hub_user_interventions` |
| 原子发消息（含确认框保护） | `rexkit hub tell <target> "<msg>" --json` | `hub_send` |
| 标准化派活（支持任务文件与 swarm） | `rexkit hub dispatch <target> --task-file <path> [--swarm] --json` | `hub_dispatch` |
| 启动、重启、关闭对话 | `rexkit hub spawn\|restart\|close ...` | `hub_spawn` / `hub_restart` / `hub_close` |
| 多对话分组、拆分与排序 | `rexkit hub group\|ungroup\|regroup\|sort ...` | `hub_group` / `hub_ungroup` / `hub_sort_tabs` |
| 等待状态变化或聚焦标签 | `rexkit hub wait ...` / `rexkit hub focus <target>` | `hub_wait_events` / `hub_focus` |
| 打开实时对话态势看板 | `rexkit hub dashboard [--mode split\|float\|window]` | `hub_dashboard` |

## 总控标准巡视与派活流程

1. 先执行 `hub_patrol` 获取报错、等待确认、空闲待派和跨引擎用户新插话。
2. 对状态异常或需要确认细节的对话，调用 `hub_inspect`（先 `summary`，需要时再查 `recent_turns` 或 `errors`）。
3. 发消息前遵守确认框保护：目标处于 `awaiting_approval` 时，默认不强发，避免误触发交互选项。
4. 派发任务优先用 `hub_dispatch`，自动约定 `.reply.md` 并附带统一的 `rexkit hub tell` / `hub_send` 回报指令。
5. 等待子对话完成时使用 `hub_wait_events`，避免死循环轮询。

## 标准接入与自检

- 预览安装计划（不修改系统）：`rexkit install`
- 执行标准 4 步接入（软链 `~/.local/bin/rexkit`、安装 `~/.config/rex/rexkit/init.lua` 并 `rex config reload` 自动保活 `companion`、注册 Magpie MCP、安装 Skill，不装任何 LaunchAgent）：`rexkit install --apply`
- 管理物理 `Cmd+Click` 伴侣：`rexkit companion --status|--ensure|--toggle|--stop`，或在 Rex 命令面板运行 `RexKit: Toggle Cmd+Click Helper`
- 环境自检：`rexkit doctor --json`
