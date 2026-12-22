---
name: rexkit
description: 使用 rexkit 统一打开终端路径、预览 Markdown 与 Mermaid 图表，以及跨引擎（Claude Code / Antigravity / Codex）发现、巡视、派活和编排 Rex 对话。
---

# rexkit

`rexkit` 是 Rex 终端的统一伴侣工具，提供 CLI、MCP Server、macOS `Cmd+Click` 伴侣、原生预览窗口和跨引擎对话管理（Hub）。

## 常用能力

### 1. 智能打开路径

支持绝对路径、`~/`、`./`、`../`、裸相对路径、`file://`、`git diff` `a/` `b/` 前缀，以及 `:line:col`、`(line,col)`、`#L10-L20`、`#anchor` 等后缀。目录默认用 Finder 打开，Markdown 默认用原生预览窗口打开，代码文件默认定位到 Cursor 行列号。

- CLI：`rexkit open <target> [--cwd <dir>] [--session <id>] [--block <id>] [--alt] [--dry-run] [--json]`
- 扫描当前终端屏幕所有路径：`rexkit scan [--session <id>] [--block <id>] [--json]`
- MCP：`open_path`

### 2. 原生 Markdown 与 Mermaid 预览

单实例多 Tab 原生窗口（macOS `WKWebView`），离线渲染 GFM、代码高亮、TOC 大纲、热重载与内嵌 Mermaid；支持独立 Mermaid 缩放、平移与导出 SVG/PNG。

- 预览 Markdown 文件或 stdin：`rexkit view md <file|--stdin> [--title <t>] [--anchor <a>] [--pin] [--no-watch]`
- 预览 Mermaid 文件、stdin 或当前屏代码块：`rexkit view mermaid [file|--stdin|--from-screen] [--title <t>] [--pin]`
- MCP：`preview_markdown`、`preview_mermaid`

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
| 打开实时对话态势看板 | `rexkit hub dashboard` | — |

## 总控标准巡视与派活流程

1. 先执行 `hub_patrol` 获取报错、等待确认、空闲待派和跨引擎用户新插话。
2. 对状态异常或需要确认细节的对话，调用 `hub_inspect`（先 `summary`，需要时再查 `recent_turns` 或 `errors`）。
3. 发消息前遵守确认框保护：目标处于 `awaiting_approval` 时，默认不强发，避免误触发交互选项。
4. 派发任务优先用 `hub_dispatch`，自动约定 `.reply.md` 并附带统一的 `rexkit hub tell` / `hub_send` 回报指令。
5. 等待子对话完成时使用 `hub_wait_events`，避免死循环轮询。

## 环境检查与安装

- 自检：`rexkit doctor --json`
- 查看安装计划（不改动系统）：`rexkit install`
- 执行本地安装：`rexkit install --apply`
- 注册到 Magpie MCP：`magpie library mcp add rexkit ~/.local/bin/rexkit mcp --local`
