use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use crate::config::{Config, PreviewMode};
use crate::hub::{
    CloseRequest, DispatchRequest, FocusRequest, GroupRequest, HubService, InspectDepth,
    InspectRequest, InterventionsRequest, ListFilter, PatrolRequest, RestartRequest, SendRequest,
    SortTabsRequest, SpawnRequest, UngroupRequest, WaitEventsRequest,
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

    // Notifications carry no `id` and expect no JSON-RPC response.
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
                    let text = serde_json::to_string_pretty(&val)
                        .unwrap_or_else(|_| val.to_string());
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
        json!({
            "name": "open_path",
            "description": "智能解析并打开文件或目录，支持 ~/、./、../、裸相对路径、file://、git diff 前缀、行列号（:42:10 / (42,10) / #L10-L20）和锚点。",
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
                    "session": { "type": "string", "description": "可选 Rex session ID，用于指定内嵌分屏/浮层所在会话" },
                    "block": { "type": "string", "description": "可选 Rex block ID，用于指定 split 锚点窗格" },
                    "watch": { "type": "boolean", "description": "文件变更时自动热刷新（默认跟随配置）" },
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
            "description": "打开 Rex Hub 实时对话态势看板（默认 Rex 右侧分屏 TUI 内嵌，支持 split / float / window 三种模式）。",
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
            "name": "hub_list",
            "description": "列出 Rex 上全部活跃对话，包含引擎类型（claude/agy/codex/opencode/shell）、OSC 7501 融合状态、cwd 与 Git 信息。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "可选，仅筛选指定 Rex session ID 或名称" },
                    "engine": { "type": "string", "description": "可选，按引擎过滤：claude | agy | codex | opencode | shell" },
                    "state": { "type": "string", "description": "可选，按状态过滤：awaiting_approval | error | working | idle" },
                    "include_shell": { "type": "boolean", "description": "是否包含普通 shell 窗格（默认 true）" }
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
            "description": "一键全局巡视：汇总报错/拦截、等待确认框、空闲待派对话，以及跨引擎（Claude/AGY/Codex）用户新插话。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "可选，仅巡视指定 Rex session" },
                    "consumer": { "type": "string", "description": "游标消费者名称（默认 default）" },
                    "advance_cursor": { "type": "boolean", "description": "巡视后是否推进该消费者的用户插话游标（默认 false）" }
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
            "description": "向指定 Rex 对话原子发送消息（paste + enter），带确认框保护与投递回执校验。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "目标对话 label 或 block_id" },
                    "message": { "type": "string", "description": "要发送的消息正文" },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "wait_approval_secs": { "type": "integer", "minimum": 0, "maximum": 600, "description": "若目标在等待确认框，最多等待秒数（默认 0 直接返回 BlockedByApproval）" },
                    "force": { "type": "boolean", "description": "跳过确认框保护强制投递（谨慎使用）" },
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
                    "swarm": { "type": "boolean", "description": "是否自动添加 /swarm 前缀" },
                    "reply_file": { "type": "string", "description": "可选回报文件路径（默认 <task_file>.reply.md）" },
                    "wait_approval_secs": { "type": "integer", "minimum": 0, "maximum": 600, "description": "遇到确认框时最多等待秒数" }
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
                        "enum": ["claude", "agy", "codex", "shell"],
                        "description": "启动的引擎类型，默认 claude"
                    },
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" },
                    "prompt": { "type": "string", "description": "可选初始提示词" },
                    "task_file": { "type": "string", "description": "可选初始交接任务文件" },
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
                    "engine": { "type": "string", "enum": ["claude", "agy", "codex", "shell"], "description": "可选，覆盖重启后的引擎" },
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
                        "description": "可选，触发返回的目标状态列表，例如 [\"idle\", \"error\", \"awaiting_approval\"]"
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
                    "session": { "type": "string", "description": "可选 Rex session ID 或名称" }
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
        Some(other) => Err(anyhow!("invalid preview mode `{other}`, expected split|float|window")),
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
                None => Err(anyhow!("未找到有效路径或目标：{target}")),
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
            let res = crate::preview::open_request(req, cfg)?;
            Ok(serde_json::to_value(res)?)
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
        "hub_list" => {
            let svc = HubService::new(cfg.clone())?;
            let filter = ListFilter {
                session: opt_str(args, "session"),
                engine: opt_str(args, "engine"),
                state: opt_str(args, "state"),
                include_shell: opt_bool(args, "include_shell").unwrap_or(true),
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
                depth,
                turns: opt_usize(args, "turns"),
            };
            Ok(serde_json::to_value(svc.inspect(req)?)?)
        }
        "hub_patrol" => {
            let svc = HubService::new(cfg.clone())?;
            let req = PatrolRequest {
                session: opt_str(args, "session"),
                consumer: opt_str(args, "consumer").unwrap_or_else(|| "default".into()),
                advance_cursor: opt_bool(args, "advance_cursor").unwrap_or(false),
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
                wait_approval_secs: opt_u64(args, "wait_approval_secs").unwrap_or(0),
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
                swarm: opt_bool(args, "swarm").unwrap_or(false),
                reply_file: opt_str(args, "reply_file").map(PathBuf::from),
                wait_approval_secs: opt_u64(args, "wait_approval_secs").unwrap_or(0),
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
                prompt: opt_str(args, "prompt"),
                task_file: opt_str(args, "task_file").map(PathBuf::from),
                focus: opt_bool(args, "focus").unwrap_or(false),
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
    fn mcp_tools_list_exposes_all_18_tools_with_valid_schemas() {
        let cfg = Config::default();
        let resp = handle_raw_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            &cfg,
        )
        .expect("tools/list response");
        let tools = resp["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 18);

        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for expected in [
            "open_path",
            "preview_markdown",
            "preview_mermaid",
            "hub_dashboard",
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
