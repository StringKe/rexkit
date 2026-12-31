use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use crate::config::{Config, PreviewMode};
use crate::hub::{
    ApprovalsRequest, ApproveRequest, AskRequest, CheckpointSetRequest, CloseRequest, DenyRequest,
    DiffAnnotateAddRequest, DiffSendBatchRequest, DispatchRequest, FocusRequest, GateCreateRequest,
    GateResolveRequest, GroupRequest, HistoryResumeRequest, HistorySearchRequest, HubService,
    InspectDepth, InspectRequest, InterventionsRequest, ListFilter, MailCheckRequest,
    MailSendRequest, PatrolRequest, RestartRequest, RunCreateRequest, SendRequest, SortTabsRequest,
    SpawnRequest, TaskCreateRequest, TaskUpdateRequest, UngroupRequest, WaitEventsRequest,
    WorkerDoneRequest, WorkerStartRequest, WorktreeCleanRequest, WorktreeCreateRequest,
};
use crate::opener::{HitTarget, ResolveContext};
use crate::preview::{PreviewOpenOptions, PreviewRequest};
use crate::rex_client::RexClient;

const PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

pub fn run_stdio_server(cfg: Config) -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = handle_raw_line(trimmed, &cfg) {
            let encoded = serde_json::to_string(&resp)?;
            writeln!(out, "{encoded}")?;
            out.flush()?;
        }
    }
    Ok(())
}

pub fn handle_raw_line(line: &str, cfg: &Config) -> Option<Value> {
    let req: JsonRpcRequest = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => {
            return Some(
                serde_json::to_value(JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("Parse error: {e}"),
                        data: None,
                    }),
                })
                .unwrap_or_else(|_| json!({"jsonrpc": "2.0", "id": null})),
            );
        }
    };

    let id = req.id?;

    let resp = match req.method.as_str() {
        "initialize" => {
            let requested_version = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(PROTOCOL_VERSION);
            ok_response(
                id,
                json!({
                    "protocolVersion": requested_version,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "rexkit",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            )
        }
        "ping" => ok_response(id, json!({})),
        "tools/list" => ok_response(id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let tool_name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match dispatch_tool_call(tool_name, &args, cfg) {
                Ok(val) => {
                    let text =
                        serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
                    ok_response(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }),
                    )
                }
                Err(e) => ok_response(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": format!("error: {e}") }],
                        "isError": true
                    }),
                ),
            }
        }
        other => err_response(id, -32601, format!("Method not found: {other}")),
    };

    serde_json::to_value(resp).ok()
}

fn ok_response(id: Value, result: Value) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    }
}

fn err_response(id: Value, code: i64, message: String) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message,
            data: None,
        }),
    }
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        // --- Opener & Preview ---
        json!({
            "name": "open_path",
            "description": "智能解析并打开文件、目录或可执行二进制，支持 ~/、./、../、裸相对路径、file://、git diff 前缀、行列号和锚点。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "待解析和打开的路径、file:// URL 或带行号锚点的字符串" },
                    "cwd": { "type": "string", "description": "可选工作目录，用于解析相对路径" },
                    "session": { "type": "string", "description": "可选 Rex session ID" },
                    "block": { "type": "string", "description": "可选 Rex block ID，用于读取终端上下文目录" },
                    "alt": { "type": "boolean", "description": "是否使用目录的次级打开动作（等价 Option 键）" },
                    "dry_run": { "type": "boolean", "description": "仅解析与预览分发动作，不实际启动外部程序" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "preview_markdown",
            "description": "预览 Markdown 文件或内联正文（默认 Rex 右侧分屏内嵌，支持 split / float / window 三种模式，以及热重载、锚点、置顶）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Markdown 文件路径（与 content 二选一）" },
                    "content": { "type": "string", "description": "内联 Markdown 正文（与 path 二选一）" },
                    "title": { "type": "string", "description": "可选标签页/窗格标题" },
                    "anchor": { "type": "string", "description": "可选标题锚点（不含或含 #）" },
                    "mode": { "type": "string", "enum": ["split", "float", "window"], "description": "预览模式，缺省使用配置默认值（split）" },
                    "session": { "type": "string", "description": "可选 Rex session ID" },
                    "block": { "type": "string", "description": "可选 Rex block ID" },
                    "watch": { "type": "boolean", "description": "文件变更时自动热刷新" },
                    "pin": { "type": "boolean", "description": "独立窗口模式是否置顶" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "preview_mermaid",
            "description": "渲染 Mermaid 图表（默认 Rex 右侧分屏 Kitty Graphics 内嵌渲染，支持 split / float / window 三种模式）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "Mermaid 图表源码" },
                    "title": { "type": "string", "description": "可选图表标题" },
                    "mode": { "type": "string", "enum": ["split", "float", "window"], "description": "预览模式，缺省使用配置默认值（split）" },
                    "session": { "type": "string", "description": "可选 Rex session ID" },
                    "block": { "type": "string", "description": "可选 Rex block ID" },
                    "pin": { "type": "boolean", "description": "独立窗口模式是否置顶" }
                },
                "required": ["code"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_dashboard",
            "description": "打开 Rex Hub 四态分诊实时态势看板（默认 Rex 右侧分屏 TUI 内嵌，支持 split / float / window 三种模式）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["split", "float", "window"], "description": "展示模式，缺省使用配置默认值（split）" },
                    "session": { "type": "string", "description": "可选 Rex session ID" },
                    "block": { "type": "string", "description": "可选 Rex block ID" },
                    "pin": { "type": "boolean", "description": "独立窗口模式是否置顶" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_desk",
            "description": "本机调度台。查询在岗职责、按业务结果签收和验收，保留暂停与换代记录。只接受当前 Rex 实例身份。资金、发布、对外操作仅能登记已核实的结果，不执行。",
            "inputSchema": {
                "type":"object","properties":{
                    "action":{"type":"string","enum":["who","board","snapshot","roles","log","init","register","ack","create","adopt","start","depend","pause","resume","note","wait","offer","claim","submit","reject","accept","published","verify","revise","reopen","cancel-task","effect","unlock","receive","process","prepare","ready","switch","cancel","retire","limits","seal","rebind"]},
                    "data":{"type":"object","description":"操作字段。任务变更带 task_id 和 revision，角色换代带 name 和 epoch，唯一 request_id 支持安全重试。"},
                    "preview":{"type":"boolean"}
                },"required":["action"],"additionalProperties":false
            }
        }),
        // --- Phase 1: Orca Orchestration (Run / Task DAG / Worker / Mailbox / Ask & Gate) ---
        json!({
            "name": "hub_run_create",
            "description": "创建一个持久化编排 Run 命名空间与协调者收件箱（run:<id>），默认自动绑定当前 Rex 窗格为协调者以便自动唤醒。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "objective": { "type": "string", "description": "本次编排任务的总体目标" },
                    "coordinator_block_id": { "type": "string", "description": "可选：显式指定协调者 Rex block ID（缺省自动从 rex whoami 捕获）" },
                    "coordinator_session_id": { "type": "string", "description": "可选：显式指定协调者 Rex session ID" }
                },
                "required": ["objective"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_run_list",
            "description": "列出所有编排 Run 及其任务计数与打开的 Gate 数量。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "hub_run_show",
            "description": "查看指定 Run 的完整状态（任务 DAG、活跃与历史 Dispatch、打开的 Gate、最新邮件）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "Run ID" }
                },
                "required": ["run_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_task_create",
            "description": "在 Run 中创建任务项，支持通过 depends_on 声明 DAG 依赖（依赖未完成自动置 pending，满足后自动解锁为 ready）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "所属 Run ID" },
                    "title": { "type": "string", "description": "任务简短标题" },
                    "spec": { "type": "string", "description": "任务详细规格与完成条件" },
                    "depends_on": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选前置依赖 task_id 列表"
                    }
                },
                "required": ["run_id", "title", "spec"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_task_list",
            "description": "列出任务列表（可按 run_id 筛选）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "可选 Run ID 筛选" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_task_update",
            "description": "更新任务的进度注记（note）、状态或结构化产出（result）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "任务 ID" },
                    "note": { "type": "string", "description": "可选阶段进展注记" },
                    "status": { "type": "string", "description": "可选目标状态：pending | ready | dispatched | completed | failed | blocked" },
                    "result": { "description": "可选 JSON 产出对象或字符串" }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_worker_start",
            "description": "为任务启动隔离 Worker（支持自动新建 worktree 与标准回报 Preamble 注入），返回紧凑回执与下一步建议命令。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "目标 Task ID" },
                    "agent": { "type": "string", "enum": ["claude", "agy", "codex", "opencode", "grok", "shell"], "description": "执行的引擎类型，默认 claude" },
                    "worktree_mode": { "type": "string", "description": "Worktree 模式：new | current | <已有路径>" },
                    "repo": { "type": "string", "description": "可选仓库根目录（worktree_mode=new 时使用）" },
                    "branch_from": { "type": "string", "description": "可选基准分支（如 origin/main）" },
                    "model": { "type": "string", "description": "可选模型名称" },
                    "label": { "type": "string", "description": "可选 Rex 标签名称" },
                    "session": { "type": "string", "description": "可选 Rex session ID" },
                    "host": { "type": "string", "description": "可选目标 Rex 主机名（如 devbox-nl）" },
                    "dry_run": { "type": "boolean", "description": "仅创建 Dispatch 记录与 Preamble，不实际启动 Rex 窗格" }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_worker_done",
            "description": "权威回报 Worker 完成：严格校验 dispatch_id 为当前活跃执行，记录产出、发 worker_done 邮件、自动解锁下游 DAG 任务并默认推醒 Run 协调者。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "任务 ID" },
                    "dispatch_id": { "type": "string", "description": "当前活跃 Dispatch ID" },
                    "outcome": { "type": "string", "enum": ["succeeded", "failed"], "description": "执行结果" },
                    "body": { "type": "string", "description": "结论摘要与验证结果" },
                    "files_modified": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "改动文件路径列表"
                    },
                    "wake": { "type": "boolean", "description": "是否自动向 Run 协调者终端投递唤醒提示（默认 true）" }
                },
                "required": ["task_id", "dispatch_id", "outcome"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_worker_show",
            "description": "查看指定 Dispatch 的完整元数据、状态、worktree 与关联窗格。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dispatch_id": { "type": "string", "description": "Dispatch ID" }
                },
                "required": ["dispatch_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_worker_read",
            "description": "读取 Worker 输出：活跃时读取实时 Rex 屏，释放后自动读取 SQLite 归档输出。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dispatch_id": { "type": "string", "description": "Dispatch ID" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50000, "description": "可选最大字符或行数限制" }
                },
                "required": ["dispatch_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_worker_release",
            "description": "将 Worker 最终输出归档到 SQLite 并安全关闭其 Rex 窗格，释放后仍可随时 hub_worker_read。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dispatch_id": { "type": "string", "description": "Dispatch ID" }
                },
                "required": ["dispatch_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_worker_retry",
            "description": "为已失败或中止的 Dispatch 发起新一次重试执行。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dispatch_id": { "type": "string", "description": "原 Dispatch ID" },
                    "agent": { "type": "string", "enum": ["claude", "agy", "codex", "opencode", "grok", "shell"], "description": "可选，切换重试引擎" }
                },
                "required": ["dispatch_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_worker_stop",
            "description": "停止正在运行的 Worker 并将 Dispatch 标记为 stopped。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dispatch_id": { "type": "string", "description": "Dispatch ID" }
                },
                "required": ["dispatch_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_mail_send",
            "description": "向结构化持久化邮箱发消息，支持单发（run:<id>/dispatch:<id>/block:<id>）与群发（@all/@idle/@claude/@codex/@agy/@worktree:<path>）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": { "type": "string", "description": "收件地址或群发选择器" },
                    "subject": { "type": "string", "description": "邮件主题" },
                    "body": { "type": "string", "description": "邮件正文" },
                    "msg_type": { "type": "string", "enum": ["dispatch", "worker_done", "status", "question", "answer", "escalation", "heartbeat"], "description": "可选消息类型" },
                    "run_id": { "type": "string", "description": "可选关联 Run ID" },
                    "from_addr": { "type": "string", "description": "可选发件地址" },
                    "task_id": { "type": "string", "description": "可选关联 Task ID" },
                    "dispatch_id": { "type": "string", "description": "可选关联 Dispatch ID" },
                    "wake": { "type": "boolean", "description": "是否顺带向对应活跃 Rex 窗格发送轻唤醒提示" }
                },
                "required": ["to", "body"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_mail_check",
            "description": "FIFO 检查持久化邮箱消息（默认取出未读并标记 acked_at，支持 peek/all/wait）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "可选 Run ID" },
                    "to_addr": { "type": "string", "description": "可选收件地址过滤" },
                    "peek": { "type": "boolean", "description": "仅查看不标记已读" },
                    "all": { "type": "boolean", "description": "包含已读历史邮件" },
                    "wait_secs": { "type": "integer", "minimum": 0, "maximum": 600, "description": "若当前无未读邮件，最长等待秒数" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_ask",
            "description": "Worker 遇到阻塞决策时发起结构化提问（自动创建 Gate 与 question 邮件并默认推醒 Run 协调者，可选等待决议）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "可选所属 Run ID（可从 task_id 自动推断）" },
                    "task_id": { "type": "string", "description": "可选 Task ID" },
                    "dispatch_id": { "type": "string", "description": "可选 Dispatch ID" },
                    "question": { "type": "string", "description": "需要拍板的问题" },
                    "options": { "type": "array", "items": { "type": "string" }, "description": "可选候选项列表" },
                    "wait_secs": { "type": "integer", "minimum": 0, "maximum": 600, "description": "等待决议的最长秒数" },
                    "wake": { "type": "boolean", "description": "是否自动向 Run 协调者终端投递唤醒提示（默认 true）" }
                },
                "required": ["question"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_gate_create",
            "description": "显式创建阻塞决策门（卡住关联任务直至决议）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "可选所属 Run ID（可从 task_id 自动推断）" },
                    "task_id": { "type": "string", "description": "可选 Task ID" },
                    "dispatch_id": { "type": "string", "description": "可选 Dispatch ID" },
                    "question": { "type": "string", "description": "决策问题描述" },
                    "options": { "type": "array", "items": { "type": "string" }, "description": "可选候选项列表" }
                },
                "required": ["question"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_gate_resolve",
            "description": "决议并解锁 Gate（首次决议锁定防冲突，不同答案返回 answer_conflict；自动恢复下游任务）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "gate_id": { "type": "string", "description": "Gate ID" },
                    "resolution": { "type": "string", "description": "最终决议内容" },
                    "resolved_by": { "type": "string", "description": "可选决议人标识" }
                },
                "required": ["gate_id", "resolution"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_gate_list",
            "description": "列出打开或全部决策门。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "可选 Run ID 过滤" },
                    "open_only": { "type": "boolean", "description": "是否仅返回未解决的 Gate（默认 true）" }
                },
                "additionalProperties": false
            }
        }),
        // --- Phase 2: Worktree, Checkpoints & History FTS5 ---
        json!({
            "name": "hub_wt_create",
            "description": "创建隔离 Git Worktree，自动应用 .worktreeinclude 复制与共享目录链接，可选在 Rex 中拉起 Agent。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Worktree 与分支名称" },
                    "repo": { "type": "string", "description": "可选主仓库路径" },
                    "from_ref": { "type": "string", "description": "可选基准引用（如 origin/main）" },
                    "agent": { "type": "string", "enum": ["claude", "agy", "codex", "opencode", "grok", "shell"], "description": "可选启动引擎" },
                    "spawn_in_rex": { "type": "boolean", "description": "创建后是否立即在 Rex 启动对应引擎" },
                    "session": { "type": "string", "description": "可选 Rex session ID" },
                    "prompt": { "type": "string", "description": "可选首条提示词" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_wt_list",
            "description": "列出 Git Worktree、脏文件数、活跃 Rex 窗格及最新 Checkpoint。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "可选主仓库路径" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_wt_clean",
            "description": "移除指定 Git Worktree（可选 force 与删除对应分支）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "待清理 Worktree 目录路径" },
                    "force": { "type": "boolean", "description": "是否强制移除" },
                    "delete_branch": { "type": "boolean", "description": "是否同时删除对应本地分支" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_checkpoint_set",
            "description": "为当前或指定 Worktree 写入结构化进度检查点与卡片状态（todo|in-progress|in-review|completed）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "可选 Worktree 目录路径（默认当前目录）" },
                    "comment": { "type": "string", "description": "进度摘要：刚做了什么、改了哪、下一步" },
                    "card_status": { "type": "string", "enum": ["todo", "in-progress", "in-review", "completed"], "description": "卡片状态" },
                    "updated_by": { "type": "string", "description": "可选更新者标识" }
                },
                "required": ["comment"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_checkpoint_get",
            "description": "读取指定 Worktree 的最新 Checkpoint。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Worktree 目录路径" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_history_search",
            "description": "基于 SQLite FTS5 跨引擎全文搜索本机全部历史会话（Claude/Codex/AGY/OpenCode），返回 First Prompt、摘要与恢复命令。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "检索关键词（留空按最新时间排序返回）" },
                    "agent": { "type": "string", "enum": ["claude", "codex", "agy", "opencode"], "description": "可选按引擎过滤" },
                    "repo_filter": { "type": "string", "description": "可选按目录/仓库子串过滤" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "最大返回条数" },
                    "refresh": { "type": "boolean", "description": "查询前是否增量扫描更新本地日志索引（默认 true）" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_history_resume",
            "description": "按历史 session_id 在原工作目录于 Rex 新标签或分屏一键恢复对话。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "历史会话 ID" },
                    "in_split": { "type": "boolean", "description": "是否在当前 Rex 窗格旁分屏打开" },
                    "target_session": { "type": "string", "description": "可选目标 Rex session ID" }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
        // --- Phase 3: AI Diff Review & Batch Line Annotations ---
        json!({
            "name": "hub_diff_collect",
            "description": "采集指定仓库或对话目录相对基准分支的结构化 Git Diff、已有批注与活跃 Agent 列表。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "仓库路径或活跃对话 label/block_id" },
                    "base_ref": { "type": "string", "description": "可选基准分支/引用（如 origin/main）" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_diff_review",
            "description": "打开交互式 AI Diff 行级批注审阅视图（支持 window 完整批注界面与 split/float 彩色终端查看器）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "仓库或 worktree 目录路径" },
                    "base_ref": { "type": "string", "description": "可选基准引用" },
                    "target_agent": { "type": "string", "description": "可选默认回传的目标 Agent" },
                    "title": { "type": "string", "description": "可选窗口标题" },
                    "mode": { "type": "string", "enum": ["split", "float", "window"], "description": "展示模式" },
                    "session": { "type": "string", "description": "可选 Rex session ID" },
                    "block": { "type": "string", "description": "可选 Rex block ID" },
                    "pin": { "type": "boolean", "description": "独立窗口模式是否置顶" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_diff_annotate_add",
            "description": "在指定文件的单行或行号范围上添加持久化 Diff 审阅批注。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_root": { "type": "string", "description": "仓库根目录" },
                    "file_path": { "type": "string", "description": "仓库内相对文件路径" },
                    "start_line": { "type": "integer", "minimum": 1, "description": "起始行号" },
                    "end_line": { "type": "integer", "minimum": 1, "description": "结束行号（默认等于 start_line）" },
                    "comment": { "type": "string", "description": "审阅批注内容" }
                },
                "required": ["repo_root", "file_path", "start_line", "comment"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_diff_annotate_resolve",
            "description": "将指定 Diff 批注标记为已解决或重新打开。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "批注 ID" },
                    "resolved": { "type": "boolean", "description": "true 为已解决，false 为重新打开" }
                },
                "required": ["id", "resolved"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_diff_annotate_clear",
            "description": "清理指定仓库的全部或已解决 Diff 批注。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_root": { "type": "string", "description": "仓库根目录" },
                    "resolved_only": { "type": "boolean", "description": "是否仅清理已解决批注（默认 false）" }
                },
                "required": ["repo_root"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_diff_send_batch",
            "description": "将指定仓库全部未解决行级批注打包成带精确 file:start-end 锚点的修订指令，一次性批量发送给目标 Agent。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_root": { "type": "string", "description": "仓库根目录" },
                    "target_agent": { "type": "string", "description": "目标 Agent 的 label、block_id 或邮箱地址" },
                    "session": { "type": "string", "description": "可选 Rex session ID" },
                    "resolve_after_send": { "type": "boolean", "description": "发送成功后是否自动将批注标为已解决" }
                },
                "required": ["repo_root", "target_agent"],
                "additionalProperties": false
            }
        }),
        // --- Safe Approval Engine ---
        json!({
            "name": "hub_approvals",
            "description": "列出所有处于 awaiting_approval 确认框卡住的对话、提取的完整待执行命令与安全评级（safe_whitelist/needs_review/high_risk_blocked），可选按严格白名单自动放行并唤醒协调者。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "可选，仅检查指定 Rex session" },
                    "auto_approve": { "type": "boolean", "description": "是否对 SafeWhitelist 命令自动放行并记审计（高危/未知绝不自动放行）" },
                    "wake_coordinator": { "type": "string", "description": "可选，遇到需审阅或高危弹窗时自动唤醒指定协调者（label 或 block_id）" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_approve",
            "description": "安全审批放行指定对话的待确认命令弹窗（受 allow_coordinator_approve 开关保护，硬黑名单高危命令拒绝放行除非显式 force，并记录审计日志）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "目标对话 label 或 block_id" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "reason": { "type": "string", "description": "审批说明（写入审计日志）" },
                    "force": { "type": "boolean", "description": "强制覆盖高危拦截（极度谨慎，默认 false）" },
                    "actor": { "type": "string", "description": "审批操作者标识（默认 coordinator）" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_deny",
            "description": "取消指定对话的待确认弹窗（发送 Escape），并可选注入替代建议（例如改用标准 POSIX 管道拆分命令），记录审计日志。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "目标对话 label 或 block_id" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "reason": { "type": "string", "description": "拒绝原因或给子对话的替代命令建议" },
                    "actor": { "type": "string", "description": "操作者标识（默认 coordinator）" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_approval_log",
            "description": "查询 SQLite 中的命令审批与高危拦截审计日志。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "最大返回条数（默认 20）" }
                },
                "additionalProperties": false
            }
        }),
        // --- Core Discovery, Patrol, Delivery & Layout ---
        json!({
            "name": "hub_hosts",
            "description": "列出本机及已知远端 Rex 主机及其能力标签（capabilities）。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_list",
            "description": "列出 Rex 上全部活跃对话，包含四态分诊（needs_you/working/done/idle）、引擎类型、OSC 7501 状态、cwd、Git 信息与检查点。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "可选，仅筛选指定 Rex session ID 或名称" },
                    "engine": { "type": "string", "description": "可选，按引擎过滤：claude | agy | codex | opencode | grok | shell" },
                    "state": { "type": "string", "description": "可选，按状态过滤：awaiting_approval | error | working | idle" },
                    "include_shell": { "type": "boolean", "description": "是否包含普通 shell 窗格（默认 true）" },
                    "host": { "type": "string", "description": "可选，指定查询的 Rex 主机名（如 devbox-nl）" },
                    "all_hosts": { "type": "boolean", "description": "是否聚合查询本机与全部已知远端主机" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_inspect",
            "description": "按需深度查看指定对话的结构化状态与上下文（支持 summary / recent_turns / errors / raw_screen）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "目标对话的 label、window_label、block_id 或后缀" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称，用于同名消歧" },
                    "host": { "type": "string", "description": "可选，目标所在的 Rex 主机名（如 devbox-nl）" },
                    "depth": {
                        "type": "string",
                        "enum": ["summary", "recent_turns", "errors", "raw_screen"],
                        "description": "查看深度，默认 summary"
                    },
                    "turns": { "type": "integer", "minimum": 1, "maximum": 50, "description": "可选，返回最近轮数" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_patrol",
            "description": "一键全局巡视：汇总报错/拦截、等待确认框（含提取的待确认命令与安全评级）、空闲待派对话，以及跨引擎用户新插话。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "可选，仅巡视指定 Rex session" },
                    "host": { "type": "string", "description": "可选，指定巡视的 Rex 主机名（如 devbox-nl）" },
                    "all_hosts": { "type": "boolean", "description": "是否聚合巡视本机与全部已知远端主机" },
                    "consumer": { "type": "string", "description": "游标消费者名称（默认 patrol）" },
                    "advance_cursor": { "type": "boolean", "description": "巡视后是否推进该消费者的用户插话游标（默认 false）" },
                    "auto_approve": { "type": "boolean", "description": "巡视时是否对命中严格白名单的确认框自动放行（默认 false）" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_user_interventions",
            "description": "按消费游标拉取全引擎（Claude Code / Antigravity / Codex）中用户新发出的真实消息（已过滤系统与工具噪音）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "consumer": { "type": "string", "description": "游标消费者名称（默认 default）" },
                    "session": { "type": "string", "description": "可选，仅拉取指定 Rex session" },
                    "since": { "type": "string", "description": "可选 RFC3339 时间戳，覆盖已存游标" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "可选最大返回条数" },
                    "advance_cursor": { "type": "boolean", "description": "是否推进游标到最新一条消息（默认 false）" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_send",
            "description": "向指定 Rex 对话原子发送消息（paste + enter），带确认框保护、用户输入草稿防混发保护与投递回执校验。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "目标对话 label 或 block_id" },
                    "message": { "type": "string", "description": "要发送的消息正文" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "host": { "type": "string", "description": "可选目标 Rex 主机名（如 devbox-nl）" },
                    "wait_approval_secs": { "type": "integer", "minimum": 0, "maximum": 600, "description": "若目标在等待确认框，最多等待秒数" },
                    "wait_typing_secs": { "type": "integer", "minimum": 0, "maximum": 600, "description": "若目标输入框存在用户未提交草稿，最多礼貌等待秒数（默认 15）" },
                    "force": { "type": "boolean", "description": "跳过确认框与草稿保护强制投递（谨慎使用）" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 300, "description": "投递回执等待超时秒数" }
                },
                "required": ["target", "message"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_dispatch",
            "description": "标准化派活：支持任务文件或内联任务正文、swarm 模式，自动约定 .reply.md 并附带统一跨引擎回报指令。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "目标对话 label 或 block_id" },
                    "task_file": { "type": "string", "description": "任务文件路径（与 task 二选一）" },
                    "task": { "type": "string", "description": "内联任务正文（与 task_file 二选一，自动落盘）" },
                    "from_label": { "type": "string", "description": "派活方对话标识，用于对方完成后回报" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "host": { "type": "string", "description": "可选目标 Rex 主机名（如 devbox-nl）" },
                    "swarm": { "type": "boolean", "description": "是否自动添加 /swarm 前缀" },
                    "reply_file": { "type": "string", "description": "可选回报文件路径（默认 <task_file>.reply.md）" },
                    "wait_approval_secs": { "type": "integer", "minimum": 0, "maximum": 600, "description": "遇到确认框时最多等待秒数" },
                    "wait_typing_secs": { "type": "integer", "minimum": 0, "maximum": 600, "description": "遇到用户未提交草稿时最多礼貌等待秒数（默认 15）" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_spawn",
            "description": "在指定目录按引擎类型（claude / agy / codex / shell）启动新对话标签并命名。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "label": { "type": "string", "description": "新对话标签名" },
                    "cwd": { "type": "string", "description": "工作目录路径" },
                    "engine": {
                        "type": "string",
                        "enum": ["claude", "agy", "codex", "opencode", "grok", "shell"],
                        "description": "启动的引擎类型，默认 claude"
                    },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "host": { "type": "string", "description": "可选目标 Rex 主机名（如 devbox-nl）" },
                    "prompt": { "type": "string", "description": "可选初始提示词" },
                    "task_file": { "type": "string", "description": "可选初始交接任务文件" },
                    "resume": { "type": "string", "description": "恢复已有引擎会话，填会话 ID" },
                    "focus": { "type": "boolean", "description": "创建后是否聚焦该标签（默认 false）" }
                },
                "required": ["label", "cwd"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_restart",
            "description": "重启指定对话，可保留原目录与引擎或切换引擎，并可选附带交接提示。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "目标对话 label 或 block_id" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "engine": { "type": "string", "enum": ["claude", "agy", "codex", "opencode", "grok", "shell"], "description": "可选，覆盖重启后的引擎" },
                    "cwd": { "type": "string", "description": "可选，覆盖工作目录" },
                    "prompt": { "type": "string", "description": "可选重启后发送的首条消息" },
                    "task_file": { "type": "string", "description": "可选重启后交接文件" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_close",
            "description": "安全关闭指定的对话标签或窗格。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "目标对话 label 或 block_id" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "force": { "type": "boolean", "description": "当对话仍在工作时是否强制关闭" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_group",
            "description": "将多个 Rex 对话窗格合并到同一标签分屏分组。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "targets": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 2,
                        "description": "需要合并到同一组的对话 label 或 block_id 列表"
                    },
                    "label": { "type": "string", "description": "可选，分组后的窗口标题" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" }
                },
                "required": ["targets"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_ungroup",
            "description": "将指定对话从合屏分组中拆出为独立标签。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "要拆出的对话 label 或 block_id" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_sort_tabs",
            "description": "按给定顺序或名称规则整理 Rex 会话内的标签顺序。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "order": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选，按优先顺序排列的标签前缀或完整名称列表"
                    },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_wait_events",
            "description": "事件驱动等待指定对话进入目标状态（idle/error/awaiting_approval）或收到新用户插话。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "targets": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选，关注的对话 label 或 block_id 列表（空表示监听全部）"
                    },
                    "states": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选，触发返回的目标状态列表"
                    },
                    "include_interventions": { "type": "boolean", "description": "收到新用户插话时是否立即唤醒返回" },
                    "consumer": { "type": "string", "description": "用于检测新插话的消费者游标名" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 3600, "description": "最长等待秒数（默认 120）" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hub_focus",
            "description": "在 Rex 中聚焦并切换到指定对话标签/窗格。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "目标对话 label 或 block_id" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "host": { "type": "string", "description": "可选目标 Rex 主机名（如 devbox-nl）" }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        }),
    ]
}

fn req_str(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("missing required string argument `{key}`"))
}

fn req_i64(args: &Value, key: &str) -> Result<i64> {
    args.get(key)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| anyhow!("missing required integer argument `{key}`"))
}

fn req_usize(args: &Value, key: &str) -> Result<usize> {
    args.get(key)
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .ok_or_else(|| anyhow!("missing required integer argument `{key}`"))
}

fn req_bool(args: &Value, key: &str) -> Result<bool> {
    args.get(key)
        .and_then(|v| v.as_bool())
        .ok_or_else(|| anyhow!("missing required boolean argument `{key}`"))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64())
}

fn opt_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(|v| v.as_u64()).map(|n| n as usize)
}

fn opt_str_vec(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn opt_preview_mode(args: &Value) -> Result<Option<PreviewMode>> {
    match opt_str(args, "mode").as_deref() {
        None => Ok(None),
        Some("split") => Ok(Some(PreviewMode::Split)),
        Some("float") => Ok(Some(PreviewMode::Float)),
        Some("window") => Ok(Some(PreviewMode::Window)),
        Some(other) => Err(anyhow!(
            "invalid preview mode `{other}`, expected split|float|window"
        )),
    }
}

fn build_resolve_context(
    cwd: Option<&str>,
    session: Option<&str>,
    block: Option<&str>,
) -> ResolveContext {
    if let Some(c) = cwd {
        return ResolveContext::from_cwd(PathBuf::from(c));
    }
    let rex = RexClient::new();
    let (sid, bid) = match (session, block) {
        (Some(s), Some(b)) => (Some(s.to_string()), Some(b.to_string())),
        _ => match rex.whoami() {
            Ok(w) => (
                session.map(str::to_string).or(w.session_id),
                block.map(str::to_string).or(w.block_id),
            ),
            Err(_) => (session.map(str::to_string), block.map(str::to_string)),
        },
    };
    if let (Some(s), Some(b)) = (sid, bid)
        && let Ok(ctx) = rex.resolve_block_context(&s, &b)
    {
        return ResolveContext::from(ctx);
    }
    let fallback_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    ResolveContext::from_cwd(fallback_cwd)
}

fn dispatch_tool_call(name: &str, args: &Value, cfg: &Config) -> Result<Value> {
    match name {
        "open_path" => {
            let target = req_str(args, "target")?;
            let cwd = opt_str(args, "cwd");
            let session = opt_str(args, "session");
            let block = opt_str(args, "block");
            let alt = opt_bool(args, "alt").unwrap_or(false);
            let dry_run = opt_bool(args, "dry_run").unwrap_or(false);
            let ctx = build_resolve_context(cwd.as_deref(), session.as_deref(), block.as_deref());
            match crate::opener::resolve_input(&target, &ctx) {
                Some(HitTarget::Path(resolved)) => {
                    let outcome = crate::opener::dispatch_target_in_context(
                        &resolved,
                        alt,
                        cfg,
                        session.as_deref(),
                        block.as_deref(),
                        dry_run,
                    )?;
                    Ok(json!({
                        "matched": "path",
                        "dry_run": dry_run,
                        "resolved": resolved,
                        "outcome": outcome,
                    }))
                }
                Some(HitTarget::PassthroughUrl(url)) => Ok(json!({
                    "matched": "passthrough_url",
                    "dry_run": dry_run,
                    "url": url,
                })),
                Some(HitTarget::Mermaid { code, title, .. }) => {
                    if dry_run {
                        Ok(json!({
                            "matched": "mermaid",
                            "dry_run": true,
                            "title": title,
                            "bytes": code.len(),
                        }))
                    } else {
                        let res = crate::preview::open_mermaid_with_opts(
                            &code,
                            PreviewOpenOptions {
                                title,
                                session_id: session,
                                block_id: block,
                                ..Default::default()
                            },
                            cfg,
                        )?;
                        Ok(serde_json::to_value(res)?)
                    }
                }
                Some(HitTarget::MissingPath(missing)) => {
                    if let Some(outcome) = crate::opener::dispatch_missing_path_in_context(
                        &missing,
                        alt,
                        cfg,
                        session.as_deref(),
                        block.as_deref(),
                        dry_run,
                    )? {
                        Ok(json!({
                            "matched": "remote_path",
                            "dry_run": dry_run,
                            "missing": missing,
                            "outcome": outcome,
                        }))
                    } else {
                        Err(anyhow!("路径不存在：{}", missing.display))
                    }
                }
                None => {
                    let missing = crate::opener::resolve_missing_absolute_input(&target, &ctx);
                    if let Some(missing) = missing
                        && let Some(outcome) = crate::opener::dispatch_missing_path_in_context(
                            &missing,
                            alt,
                            cfg,
                            session.as_deref(),
                            block.as_deref(),
                            dry_run,
                        )?
                    {
                        Ok(json!({
                            "matched": "remote_path",
                            "dry_run": dry_run,
                            "missing": missing,
                            "outcome": outcome,
                        }))
                    } else {
                        Err(anyhow!("未找到有效路径或目标：{target}"))
                    }
                }
            }
        }
        "preview_markdown" => {
            let path = opt_str(args, "path");
            let content = opt_str(args, "content");
            let title = opt_str(args, "title");
            let anchor = opt_str(args, "anchor");
            let mode = opt_preview_mode(args)?;
            let session_id = opt_str(args, "session");
            let block_id = opt_str(args, "block");
            let watch = opt_bool(args, "watch").unwrap_or(cfg.preview.watch_files);
            let pin = opt_bool(args, "pin").unwrap_or(cfg.preview.always_on_top);
            let req = match (path, content) {
                (Some(p), _) => PreviewRequest::MarkdownFile {
                    path: PathBuf::from(p),
                    anchor,
                    title,
                    watch,
                    pin,
                    mode,
                    session_id,
                    block_id,
                },
                (None, Some(c)) => PreviewRequest::MarkdownContent {
                    content: c,
                    title: title.unwrap_or_else(|| "Markdown Preview".into()),
                    pin,
                    mode,
                    session_id,
                    block_id,
                },
                (None, None) => {
                    return Err(anyhow!("preview_markdown requires either `path` or `content`"));
                }
            };
            Ok(serde_json::to_value(crate::preview::open_request(req, cfg)?)?)
        }
        "preview_mermaid" => {
            let code = req_str(args, "code")?;
            let title = opt_str(args, "title").unwrap_or_else(|| "Mermaid Diagram".into());
            let mode = opt_preview_mode(args)?;
            let session_id = opt_str(args, "session");
            let block_id = opt_str(args, "block");
            let pin = opt_bool(args, "pin").unwrap_or(cfg.preview.always_on_top);
            let res = crate::preview::open_request(
                PreviewRequest::Mermaid {
                    code,
                    title,
                    pin,
                    mode,
                    session_id,
                    block_id,
                },
                cfg,
            )?;
            Ok(serde_json::to_value(res)?)
        }
        "hub_dashboard" => {
            let mode = opt_preview_mode(args)?;
            let session_id = opt_str(args, "session");
            let block_id = opt_str(args, "block");
            let pin = opt_bool(args, "pin").unwrap_or(cfg.preview.always_on_top);
            let res = crate::preview::open_request(
                PreviewRequest::HubDashboard {
                    pin,
                    mode,
                    session_id,
                    block_id,
                },
                cfg,
            )?;
            Ok(serde_json::to_value(res)?)
        }
        // --- Phase 1 Orchestration ---
        "hub_desk" => {
            let op=req_str(args,"action")?;
            if matches!(op.as_str(),"identify"|"attach"|"detach"|"recover"|"display"|"screen") {return Err(anyhow!("仅本机 CLI 可登记终端身份"));}
            HubService::new(cfg.clone())?.desk(&op,args.get("data").cloned().unwrap_or_else(||json!({})),opt_bool(args,"preview").unwrap_or(false))
        }
        "hub_run_create" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.run_create(RunCreateRequest {
                objective: req_str(args, "objective")?,
                coordinator_block_id: opt_str(args, "coordinator_block_id"),
                coordinator_session_id: opt_str(args, "coordinator_session_id"),
            })?)?)
        }
        "hub_run_list" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.run_list()?)?)
        }
        "hub_run_show" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.run_show(&req_str(args, "run_id")?)?)?)
        }
        "hub_task_create" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.task_create(TaskCreateRequest {
                run_id: req_str(args, "run_id")?,
                title: req_str(args, "title")?,
                spec: req_str(args, "spec")?,
                depends_on: opt_str_vec(args, "depends_on"),
            })?)?)
        }
        "hub_task_list" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.task_list(opt_str(args, "run_id").as_deref())?)?)
        }
        "hub_task_update" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.task_update(TaskUpdateRequest {
                task_id: req_str(args, "task_id")?,
                note: opt_str(args, "note"),
                status: opt_str(args, "status"),
                result: args.get("result").cloned(),
            })?)?)
        }
        "hub_worker_start" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.worker_start(WorkerStartRequest {
                task_id: req_str(args, "task_id")?,
                agent: opt_str(args, "agent").unwrap_or_else(|| "claude".into()),
                worktree_mode: opt_str(args, "worktree_mode"),
                repo: opt_str(args, "repo").map(PathBuf::from),
                branch_from: opt_str(args, "branch_from"),
                model: opt_str(args, "model"),
                label: opt_str(args, "label"),
                session: opt_str(args, "session"),
                host: opt_str(args, "host"),
                dry_run: opt_bool(args, "dry_run").unwrap_or(false),
            })?)?)
        }
        "hub_worker_done" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.worker_done(WorkerDoneRequest {
                task_id: req_str(args, "task_id")?,
                dispatch_id: req_str(args, "dispatch_id")?,
                outcome: req_str(args, "outcome")?,
                body: opt_str(args, "body").unwrap_or_default(),
                files_modified: opt_str_vec(args, "files_modified"),
                wake: opt_bool(args, "wake").unwrap_or(true),
            })?)?)
        }
        "hub_worker_show" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.worker_show(&req_str(args, "dispatch_id")?)?)?)
        }
        "hub_worker_read" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.worker_read(
                &req_str(args, "dispatch_id")?,
                opt_usize(args, "limit"),
            )?)?)
        }
        "hub_worker_release" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.worker_release(&req_str(args, "dispatch_id")?)?)?)
        }
        "hub_worker_retry" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.worker_retry(
                &req_str(args, "dispatch_id")?,
                opt_str(args, "agent"),
            )?)?)
        }
        "hub_worker_stop" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.worker_stop(&req_str(args, "dispatch_id")?)?)?)
        }
        "hub_mail_send" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.mail_send(MailSendRequest {
                to: req_str(args, "to")?,
                subject: opt_str(args, "subject").unwrap_or_default(),
                body: req_str(args, "body")?,
                msg_type: opt_str(args, "msg_type"),
                run_id: opt_str(args, "run_id"),
                from_addr: opt_str(args, "from_addr"),
                task_id: opt_str(args, "task_id"),
                dispatch_id: opt_str(args, "dispatch_id"),
                wake: opt_bool(args, "wake").unwrap_or(false),
            })?)?)
        }
        "hub_mail_check" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.mail_check(MailCheckRequest {
                run_id: opt_str(args, "run_id"),
                to_addr: opt_str(args, "to_addr"),
                peek: opt_bool(args, "peek").unwrap_or(false),
                all: opt_bool(args, "all").unwrap_or(false),
                wait_secs: opt_u64(args, "wait_secs").unwrap_or(0),
            })?)?)
        }
        "hub_ask" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.ask(AskRequest {
                run_id: opt_str(args, "run_id"),
                task_id: opt_str(args, "task_id"),
                dispatch_id: opt_str(args, "dispatch_id"),
                question: req_str(args, "question")?,
                options: opt_str_vec(args, "options"),
                wait_secs: opt_u64(args, "wait_secs").unwrap_or(0),
                wake: opt_bool(args, "wake").unwrap_or(true),
            })?)?)
        }
        "hub_gate_create" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.gate_create(GateCreateRequest {
                run_id: opt_str(args, "run_id"),
                task_id: opt_str(args, "task_id"),
                dispatch_id: opt_str(args, "dispatch_id"),
                question: req_str(args, "question")?,
                options: opt_str_vec(args, "options"),
            })?)?)
        }
        "hub_gate_resolve" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.gate_resolve(GateResolveRequest {
                gate_id: req_str(args, "gate_id")?,
                resolution: req_str(args, "resolution")?,
                resolved_by: opt_str(args, "resolved_by"),
            })?)?)
        }
        "hub_gate_list" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.gate_list(
                opt_str(args, "run_id").as_deref(),
                opt_bool(args, "open_only").unwrap_or(true),
            )?)?)
        }
        // --- Phase 2: Worktree, Checkpoints & History FTS5 ---
        "hub_wt_create" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.wt_create(WorktreeCreateRequest {
                repo: opt_str(args, "repo").map(PathBuf::from),
                name: req_str(args, "name")?,
                from_ref: opt_str(args, "from_ref"),
                agent: opt_str(args, "agent"),
                spawn_in_rex: opt_bool(args, "spawn_in_rex").unwrap_or(false),
                session: opt_str(args, "session"),
                prompt: opt_str(args, "prompt"),
            })?)?)
        }
        "hub_wt_list" => {
            let svc = HubService::new(cfg.clone())?;
            let repo = opt_str(args, "repo").map(PathBuf::from);
            Ok(serde_json::to_value(svc.wt_list(repo.as_deref())?)?)
        }
        "hub_wt_clean" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.wt_clean(WorktreeCleanRequest {
                path: PathBuf::from(req_str(args, "path")?),
                force: opt_bool(args, "force").unwrap_or(false),
                delete_branch: opt_bool(args, "delete_branch").unwrap_or(false),
            })?)?)
        }
        "hub_checkpoint_set" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.checkpoint_set(CheckpointSetRequest {
                path: opt_str(args, "path").map(PathBuf::from),
                comment: req_str(args, "comment")?,
                card_status: opt_str(args, "card_status"),
                updated_by: opt_str(args, "updated_by"),
            })?)?)
        }
        "hub_checkpoint_get" => {
            let svc = HubService::new(cfg.clone())?;
            let p = PathBuf::from(req_str(args, "path")?);
            Ok(serde_json::to_value(svc.checkpoint_get(&p)?)?)
        }
        "hub_history_search" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.history_search(HistorySearchRequest {
                query: opt_str(args, "query").unwrap_or_default(),
                agent: opt_str(args, "agent"),
                repo_filter: opt_str(args, "repo_filter"),
                limit: opt_usize(args, "limit"),
                refresh: opt_bool(args, "refresh").unwrap_or(true),
            })?)?)
        }
        "hub_history_resume" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.history_resume(HistoryResumeRequest {
                session_id: req_str(args, "session_id")?,
                in_split: opt_bool(args, "in_split").unwrap_or(false),
                target_session: opt_str(args, "target_session"),
            })?)?)
        }
        // --- Phase 3: AI Diff & Annotations ---
        "hub_diff_collect" => {
            let svc = HubService::new(cfg.clone())?;
            let target = req_str(args, "target")?;
            let base_ref = opt_str(args, "base_ref");
            Ok(serde_json::to_value(
                svc.diff_collect(&target, base_ref.as_deref())?,
            )?)
        }
        "hub_diff_review" => {
            let path = PathBuf::from(req_str(args, "path")?);
            let res = crate::preview::open_request(
                PreviewRequest::DiffReview {
                    path,
                    base_ref: opt_str(args, "base_ref"),
                    target_agent: opt_str(args, "target_agent"),
                    title: opt_str(args, "title"),
                    pin: opt_bool(args, "pin").unwrap_or(cfg.preview.always_on_top),
                    mode: opt_preview_mode(args)?,
                    session_id: opt_str(args, "session"),
                    block_id: opt_str(args, "block"),
                },
                cfg,
            )?;
            Ok(serde_json::to_value(res)?)
        }
        "hub_diff_annotate_add" => {
            let svc = HubService::new(cfg.clone())?;
            let start = req_usize(args, "start_line")?;
            let end = opt_usize(args, "end_line").unwrap_or(start);
            Ok(serde_json::to_value(svc.diff_annotate_add(
                DiffAnnotateAddRequest {
                    repo_root: PathBuf::from(req_str(args, "repo_root")?),
                    file_path: req_str(args, "file_path")?,
                    start_line: start,
                    end_line: end,
                    comment: req_str(args, "comment")?,
                },
            )?)?)
        }
        "hub_diff_annotate_resolve" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.diff_annotate_resolve(
                req_i64(args, "id")?,
                req_bool(args, "resolved")?,
            )?)?)
        }
        "hub_diff_annotate_clear" => {
            let svc = HubService::new(cfg.clone())?;
            let repo = PathBuf::from(req_str(args, "repo_root")?);
            let cleared =
                svc.diff_annotate_clear(&repo, opt_bool(args, "resolved_only").unwrap_or(false))?;
            Ok(json!({ "cleared": cleared }))
        }
        "hub_diff_send_batch" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.diff_send_batch(
                DiffSendBatchRequest {
                    repo_root: PathBuf::from(req_str(args, "repo_root")?),
                    target_agent: req_str(args, "target_agent")?,
                    session: opt_str(args, "session"),
                    resolve_after_send: opt_bool(args, "resolve_after_send").unwrap_or(false),
                },
            )?)?)
        }
        // --- Safe Approval Engine ---
        "hub_approvals" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.list_or_process_approvals(
                ApprovalsRequest {
                    session: opt_str(args, "session"),
                    auto_approve: opt_bool(args, "auto_approve").unwrap_or(false),
                    wake_coordinator: opt_str(args, "wake_coordinator"),
                },
            )?)?)
        }
        "hub_approve" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.approve_conversation(
                ApproveRequest {
                    target: req_str(args, "target")?,
                    session: opt_str(args, "session"),
                    reason: opt_str(args, "reason"),
                    force: opt_bool(args, "force").unwrap_or(false),
                    actor: Some(opt_str(args, "actor").unwrap_or_else(|| "coordinator".into())),
                },
            )?)?)
        }
        "hub_deny" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.deny_conversation(DenyRequest {
                target: req_str(args, "target")?,
                session: opt_str(args, "session"),
                reason: opt_str(args, "reason"),
                actor: Some(opt_str(args, "actor").unwrap_or_else(|| "coordinator".into())),
            })?)?)
        }
        "hub_approval_log" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(
                svc.approval_log(opt_usize(args, "limit").unwrap_or(20))?,
            )?)
        }
        // --- Core Discovery, Patrol, Delivery & Layout ---
        "hub_hosts" => {
            let svc = HubService::new(cfg.clone())?;
            Ok(serde_json::to_value(svc.list_hosts()?)?)
        }
        "hub_list" => {
            let svc = HubService::new(cfg.clone())?;
            let filter = ListFilter {
                session: opt_str(args, "session"),
                engine: opt_str(args, "engine"),
                state: opt_str(args, "state"),
                include_shell: opt_bool(args, "include_shell").unwrap_or(true),
                host: opt_str(args, "host"),
                all_hosts: opt_bool(args, "all_hosts").unwrap_or(false),
            };
            Ok(serde_json::to_value(svc.list(filter)?)?)
        }
        "hub_inspect" => {
            let svc = HubService::new(cfg.clone())?;
            let depth = match opt_str(args, "depth").as_deref() {
                Some("recent_turns") => InspectDepth::RecentTurns,
                Some("errors") => InspectDepth::Errors,
                Some("raw_screen") => InspectDepth::RawScreen,
                _ => InspectDepth::Summary,
            };
            let req = InspectRequest {
                target: req_str(args, "target")?,
                session: opt_str(args, "session"),
                host: opt_str(args, "host"),
                depth,
                turns: opt_usize(args, "turns"),
            };
            Ok(serde_json::to_value(svc.inspect(req)?)?)
        }
        "hub_patrol" => {
            let svc = HubService::new(cfg.clone())?;
            let req = PatrolRequest {
                session: opt_str(args, "session"),
                host: opt_str(args, "host"),
                all_hosts: opt_bool(args, "all_hosts").unwrap_or(false),
                consumer: opt_str(args, "consumer").unwrap_or_else(|| "patrol".into()),
                advance_cursor: opt_bool(args, "advance_cursor").unwrap_or(false),
                auto_approve: opt_bool(args, "auto_approve").unwrap_or(false),
            };
            Ok(serde_json::to_value(svc.patrol(req)?)?)
        }
        "hub_user_interventions" => {
            let svc = HubService::new(cfg.clone())?;
            let req = InterventionsRequest {
                consumer: opt_str(args, "consumer").unwrap_or_else(|| "default".into()),
                session: opt_str(args, "session"),
                since: opt_str(args, "since"),
                limit: opt_usize(args, "limit"),
                advance_cursor: opt_bool(args, "advance_cursor").unwrap_or(false),
            };
            Ok(serde_json::to_value(svc.user_interventions(req)?)?)
        }
        "hub_send" => {
            let svc = HubService::new(cfg.clone())?;
            let req = SendRequest {
                target: req_str(args, "target")?,
                message: req_str(args, "message")?,
                session: opt_str(args, "session"),
                host: opt_str(args, "host"),
                wait_approval_secs: opt_u64(args, "wait_approval_secs").unwrap_or(0),
                wait_typing_secs: opt_u64(args, "wait_typing_secs").unwrap_or(15),
                force: opt_bool(args, "force").unwrap_or(false),
                timeout_secs: opt_u64(args, "timeout_secs"),
            };
            Ok(serde_json::to_value(svc.send(req)?)?)
        }
        "hub_dispatch" => {
            let svc = HubService::new(cfg.clone())?;
            let req = DispatchRequest {
                target: req_str(args, "target")?,
                task_file: opt_str(args, "task_file").map(PathBuf::from),
                task: opt_str(args, "task"),
                from_label: opt_str(args, "from_label"),
                session: opt_str(args, "session"),
                host: opt_str(args, "host"),
                swarm: opt_bool(args, "swarm").unwrap_or(false),
                reply_file: opt_str(args, "reply_file").map(PathBuf::from),
                wait_approval_secs: opt_u64(args, "wait_approval_secs").unwrap_or(0),
                wait_typing_secs: opt_u64(args, "wait_typing_secs").unwrap_or(15),
            };
            Ok(serde_json::to_value(svc.dispatch(req)?)?)
        }
        "hub_spawn" => {
            let svc = HubService::new(cfg.clone())?;
            let req = SpawnRequest {
                label: req_str(args, "label")?,
                cwd: PathBuf::from(req_str(args, "cwd")?),
                engine: opt_str(args, "engine").unwrap_or_else(|| "claude".into()),
                session: opt_str(args, "session"),
                host: opt_str(args, "host"),
                prompt: opt_str(args, "prompt"),
                task_file: opt_str(args, "task_file").map(PathBuf::from),
                focus: opt_bool(args, "focus").unwrap_or(false),
                resume: opt_str(args, "resume"),
            };
            Ok(serde_json::to_value(svc.spawn(req)?)?)
        }
        "hub_restart" => {
            let svc = HubService::new(cfg.clone())?;
            let req = RestartRequest {
                target: req_str(args, "target")?,
                session: opt_str(args, "session"),
                engine: opt_str(args, "engine"),
                cwd: opt_str(args, "cwd").map(PathBuf::from),
                prompt: opt_str(args, "prompt"),
                task_file: opt_str(args, "task_file").map(PathBuf::from),
            };
            Ok(serde_json::to_value(svc.restart(req)?)?)
        }
        "hub_close" => {
            let svc = HubService::new(cfg.clone())?;
            let req = CloseRequest {
                target: req_str(args, "target")?,
                session: opt_str(args, "session"),
                force: opt_bool(args, "force").unwrap_or(false),
            };
            Ok(serde_json::to_value(svc.close(req)?)?)
        }
        "hub_group" => {
            let svc = HubService::new(cfg.clone())?;
            let targets = opt_str_vec(args, "targets");
            if targets.len() < 2 {
                return Err(anyhow!("hub_group requires at least 2 targets"));
            }
            let req = GroupRequest {
                targets,
                label: opt_str(args, "label"),
                session: opt_str(args, "session"),
            };
            Ok(serde_json::to_value(svc.group(req)?)?)
        }
        "hub_ungroup" => {
            let svc = HubService::new(cfg.clone())?;
            let req = UngroupRequest {
                target: req_str(args, "target")?,
                session: opt_str(args, "session"),
            };
            Ok(serde_json::to_value(svc.ungroup(req)?)?)
        }
        "hub_sort_tabs" => {
            let svc = HubService::new(cfg.clone())?;
            let req = SortTabsRequest {
                order: opt_str_vec(args, "order"),
                session: opt_str(args, "session"),
            };
            Ok(serde_json::to_value(svc.sort_tabs(req)?)?)
        }
        "hub_wait_events" => {
            let svc = HubService::new(cfg.clone())?;
            let req = WaitEventsRequest {
                targets: opt_str_vec(args, "targets"),
                states: opt_str_vec(args, "states"),
                include_interventions: opt_bool(args, "include_interventions").unwrap_or(false),
                consumer: opt_str(args, "consumer").unwrap_or_else(|| "default".into()),
                timeout_secs: opt_u64(args, "timeout_secs").unwrap_or(120),
            };
            Ok(serde_json::to_value(svc.wait_events(req)?)?)
        }
        "hub_focus" => {
            let svc = HubService::new(cfg.clone())?;
            let req = FocusRequest {
                target: req_str(args, "target")?,
                session: opt_str(args, "session"),
                host: opt_str(args, "host"),
            };
            Ok(serde_json::to_value(svc.focus(req)?)?)
        }
        other => Err(anyhow!("unknown tool: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_initialize_ping_and_notification() {
        let cfg = Config::default();

        let init = handle_raw_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            &cfg,
        )
        .expect("initialize response");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "rexkit");
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");

        let notif = handle_raw_line(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            &cfg,
        );
        assert!(notif.is_none());

        let ping = handle_raw_line(r#"{"jsonrpc":"2.0","id":"p1","method":"ping"}"#, &cfg)
            .expect("ping response");
        assert_eq!(ping["id"], "p1");
        assert_eq!(ping["result"], json!({}));
    }

    #[test]
    fn mcp_tools_list_exposes_all_54_tools_with_valid_schemas() {
        let cfg = Config::default();
        let resp = handle_raw_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            &cfg,
        )
        .expect("tools/list response");
        let tools = resp["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 56);

        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for expected in [
            "open_path",
            "preview_markdown",
            "preview_mermaid",
            "hub_dashboard",
            "hub_desk",
            "hub_hosts",
            "hub_approvals",
            "hub_approve",
            "hub_deny",
            "hub_approval_log",
            "hub_run_create",
            "hub_run_list",
            "hub_run_show",
            "hub_task_create",
            "hub_task_list",
            "hub_task_update",
            "hub_worker_start",
            "hub_worker_done",
            "hub_worker_show",
            "hub_worker_read",
            "hub_worker_release",
            "hub_worker_retry",
            "hub_worker_stop",
            "hub_mail_send",
            "hub_mail_check",
            "hub_ask",
            "hub_gate_create",
            "hub_gate_resolve",
            "hub_gate_list",
            "hub_wt_create",
            "hub_wt_list",
            "hub_wt_clean",
            "hub_checkpoint_set",
            "hub_checkpoint_get",
            "hub_history_search",
            "hub_history_resume",
            "hub_diff_collect",
            "hub_diff_review",
            "hub_diff_annotate_add",
            "hub_diff_annotate_resolve",
            "hub_diff_annotate_clear",
            "hub_diff_send_batch",
            "hub_list",
            "hub_inspect",
            "hub_patrol",
            "hub_user_interventions",
            "hub_send",
            "hub_dispatch",
            "hub_spawn",
            "hub_restart",
            "hub_close",
            "hub_group",
            "hub_ungroup",
            "hub_sort_tabs",
            "hub_wait_events",
            "hub_focus",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }

        for t in tools {
            assert_eq!(t["inputSchema"]["type"], "object");
            assert_eq!(t["inputSchema"]["additionalProperties"], false);
        }
    }

    #[test]
    fn mcp_handles_parse_error_and_unknown_method() {
        let cfg = Config::default();
        let parse_err = handle_raw_line("{not json", &cfg).expect("parse error");
        assert_eq!(parse_err["error"]["code"], -32700);

        let unknown = handle_raw_line(
            r#"{"jsonrpc":"2.0","id":9,"method":"nonexistent/method"}"#,
            &cfg,
        )
        .expect("method not found");
        assert_eq!(unknown["error"]["code"], -32601);
    }
}
