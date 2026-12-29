---
name: rexkit
description: 使用 rexkit 统一打开终端路径、在 Rex 窗格内嵌或独立窗口预览 Markdown/Mermaid/看板/Diff 批注，以及使用 Orca 级跨引擎编排（Run/Task DAG/Worker/Mailbox/Gate/Worktree/Checkpoint/历史检索）管理 Rex 对话。
---

# rexkit

`rexkit` 是遵循 Rex 标准 `init.lua` 接入方式的伴侣工具，整合了智能路径打开、自动保活的 `Cmd+Click` 伴侣、Rex 窗格内嵌与独立窗口双模预览（Markdown / Mermaid / 四态分诊看板 / AI Diff 行级批注）以及 Orca 级跨引擎多 Agent 编排系统（Hub）。

## 核心能力速览

### 调度台启用时优先检查

用户在 RexKit 配置中启用了 `hub.skip_permission_prompts` 时，spawn、worker、retry 和新工作树按各引擎原生免确认方式启动。不要另加手动审批模式。业务回报只交在任调度台，实施窗与旧回退窗口不接业务。

先在本人终端执行 `rexkit hub desk who --json`。状态为 lead 或 worker 时用 `desk board` 看本人有权处理的工作，用 `desk ack` 签收工作方式。换代走 prepare、ready、switch，不能用 restart 代替。候选、回退、冻结或身份核验失败时不派单、不关窗、不代表用户批准。邮箱先查后用 receive、process 分开确认。按本机范围限定可查询的窗格和历史。指定版本的 desk-workflow 技能说明验收、交接与本人接管边界。

窗口用 `--resume` 重开后，首次执行 `rexkit hub desk who --json` 会自动接续原角色，不要手改数据库。看到 `rebind_error` 时按原因处理，或由调度台用 `desk rebind` 指定。看到 `scope_issues` 时先用 `rexkit hub scope check` 核对，再用 `rexkit hub scope repair` 写回。重开对话用 `rexkit hub spawn 标签 --cwd 目录 --resume 会话ID`，直接用 `rex window new` 前先执行 `rexkit hub trust 目录`，避免停在信任提示。

### 1. 智能路径打开与双模预览

- 路径打开：`rexkit open <target> [--cwd <dir>] [--alt] [--dry-run] [--json]`（目录进 Finder，可执行二进制 `open -R` 定位，Markdown 默认右侧分屏内嵌预览）
- 扫描当前终端屏幕路径：`rexkit scan [--json]`
- Markdown / Mermaid 预览：`rexkit view md <file|--stdin> [--mode split|float|window]`、`rexkit view mermaid [file|--from-screen] [--mode split|float|window]`
- 实时四态分诊看板：`rexkit hub dashboard [--mode split|float|window]`（按 `需我处理 -> 运行中 -> 已完成 -> 空闲(默认折叠)` 分组，支持 `i` 折叠空闲、`h` 历史检索、`d` 审阅 Diff、`w` 弹出 `WKWebView`）

### 2. Orca 级跨引擎编排（Run / Task DAG / Worker / Mailbox / Ask & Gate）

| 能力 | CLI | MCP 工具 |
| --- | --- | --- |
| 创建/列表/查看 Run（默认自动绑定当前窗格为协调者） | `rexkit hub run create [--coordinator <block_id>]\|ls\|show` | `hub_run_create` / `hub_run_list` / `hub_run_show` |
| 创建/列表/更新 Task（支持 `--depends-on` DAG） | `rexkit hub task create\|ls\|update` | `hub_task_create` / `hub_task_list` / `hub_task_update` |
| 启动/完成/查看/读输出/释放归档/重试/停止 Worker（`done` 默认推醒总控，可 `--no-wake`） | `rexkit hub worker start\|done [--no-wake]\|show\|read\|release\|retry\|stop` | `hub_worker_start` / `hub_worker_done` / `hub_worker_show` / `hub_worker_read` / `hub_worker_release` / `hub_worker_retry` / `hub_worker_stop` |
| 结构化邮箱（支持 `@all`/`@idle`/`@claude`/`@codex`/`@agy`/`@worktree:<p>`/`run:<id>`/`dispatch:<id>`） | `rexkit hub mail send\|check [--peek\|--all\|--wait]` | `hub_mail_send` / `hub_mail_check` |
| 阻塞提问与显式决策门（`ask` 默认推醒总控，首答锁定防冲突） | `rexkit hub ask [--no-wake]`、`rexkit hub gate create\|resolve\|ls` | `hub_ask` / `hub_gate_create` / `hub_gate_resolve` / `hub_gate_list` |

### 3. Worktree 隔离、Checkpoints、全历史检索与 AI Diff 批注

| 能力 | CLI | MCP 工具 |
| --- | --- | --- |
| Worktree 管理（支持 `.worktreeinclude` 与共享目录） | `rexkit hub wt create\|ls\|clean` | `hub_wt_create` / `hub_wt_list` / `hub_wt_clean` |
| 主动进度检查点（todo/in-progress/in-review/completed） | `rexkit hub checkpoint [--comment ...] [--status ...]` | `hub_checkpoint_set` / `hub_checkpoint_get` |
| 全引擎历史会话 FTS5 检索与一键 Resume | `rexkit hub search [query]`、`rexkit hub resume <session_id>` | `hub_history_search` / `hub_history_resume` |
| AI Diff 审阅与行级批注批量回传 | `rexkit hub diff [target] [--base ref]`、`rexkit hub diff-note add\|resolve\|clear\|send` | `hub_diff_collect` / `hub_diff_review` / `hub_diff_annotate_add` / `hub_diff_annotate_resolve` / `hub_diff_annotate_clear` / `hub_diff_send_batch` |

### 4. 基础巡视、投递与标签排版

| 等待状态变化或聚焦标签 | `rexkit hub wait ...` / `rexkit hub focus <target>` | `hub_wait_events` / `hub_focus` |
| 安全审批确认框（白名单自动放行、高危硬拒、审计日志） | `rexkit hub approvals [--auto]`、`rexkit hub approve\|deny <target>`、`rexkit hub approval-log` | `hub_approvals` / `hub_approve` / `hub_deny` / `hub_approval_log` |
| 打开实时对话态势看板 | `rexkit hub dashboard [--mode split\|float\|window]` | `hub_dashboard` |

## 总控标准编排流程

1. 创建命名空间：`hub_run_create`；拆分带依赖的任务图：`hub_task_create`（传入 `depends_on`）。
2. 为 `ready` 任务派发隔离 Worker：`hub_worker_start`（`worktree_mode: "new"` 自动建 worktree 并注入标准回报 Preamble）。
3. 消费进度与阻塞：`hub_mail_check`（FIFO 消费）+ `hub_gate_list` + `hub_patrol`；遇到阻塞提问时调用 `hub_gate_resolve` 解锁下游任务；遇到命令确认框卡住时，先用 `hub_approvals` 查看提取的完整命令与安全评级（`safe_whitelist` / `needs_review` / `high_risk_blocked`），确认安全后调 `hub_approve` 放行，或调 `hub_deny` 取消并附替代命令建议（高危命令默认硬拦截，绝不盲放）。
4. **用户输入草稿保护**：发消息（`hub_send` / `hub_dispatch`）若返回 `blocked_by_user_input`，表示用户正在目标输入框打字，**不要强行传 `--force` 覆盖混发**，请礼貌等待用户发出后再重试，或改用持久化邮箱 `hub_mail_send` 投递。
5. **减少 Bash 确认弹窗（POSIX 优先）**：发给 Bash 工具的命令避免使用 zsh 专有展开语法（如 `${(f)"$(...)"}`、`(${...})`、多层嵌套 `eval`），优先用标准 POSIX 管道、`while IFS= read -r` 或拆步执行，避免触发 Claude Code Bash 解析器保守确认弹窗。
6. Worker 完成后必须携带 `task_id` 与 `dispatch_id` 调 `hub_worker_done`（防旧重试错结新任务）；确认结果后调 `hub_worker_release` 归档输出并释放窗格，后续随时可 `hub_worker_read` 查阅。
7. 审阅改动用 `hub_diff_review` 留行级批注，再 `hub_diff_send_batch` 一次性打包回传给目标 Agent 修订。

## 标准接入与自检

- 预览安装计划：`rexkit install`
- 执行标准 4 步接入（软链 `~/.local/bin/rexkit`、安装 `~/.config/rex/rexkit/init.lua` + `rex config reload` 自动保活 `companion`、注册本地 Magpie MCP、安装 Skill，不装任何 LaunchAgent）：`rexkit install --apply`
- 环境自检：`rexkit doctor --json`
