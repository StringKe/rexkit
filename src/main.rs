use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, Read};
use std::path::PathBuf;

use rexkit::config::{Config, PreviewMode};
use rexkit::hub::{
    ApprovalsRequest, ApproveRequest, AskRequest, CheckpointSetRequest, CloseRequest, DenyRequest,
    DiffAnnotateAddRequest, DiffSendBatchRequest, DispatchRequest, FocusRequest, GateCreateRequest,
    GateResolveRequest, GroupRequest, HistoryResumeRequest, HistorySearchRequest, HubServerOptions,
    HubService, InspectDepth, InspectRequest, InterventionsRequest, ListFilter, MailCheckRequest,
    MailSendRequest, PatrolRequest, RegroupRequest, RestartRequest, RunCreateRequest, SendRequest,
    SortTabsRequest, SpawnRequest, TaskCreateRequest, TaskUpdateRequest, UngroupRequest,
    WaitEventsRequest, WorkerDoneRequest, WorkerStartRequest, WorktreeCleanRequest,
    WorktreeCreateRequest, run_hub_server,
};
use rexkit::install::{InstallOptions, UninstallOptions};
use rexkit::opener::{HitTarget, ResolveContext};
use rexkit::preview::{PreviewOpenOptions, PreviewRequest};
use rexkit::rex_client::RexClient;

#[derive(Debug, Parser)]
#[command(
    name = "rexkit",
    version,
    about = "Rex 终端伴侣：智能路径打开、双模 Markdown/Mermaid/Diff 预览与 Orca 级跨引擎对话编排"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// 智能解析并打开文件、目录或带行列号/锚点的目标
    Open {
        target: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long, short = 'b')]
        block: Option<String>,
        /// 使用目录次级打开动作（等价 Option 键）
        #[arg(long)]
        alt: bool,
        /// 仅解析与展示计划动作，不启动外部程序
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// 扫描当前 Rex 终端屏幕中的全部有效路径
    Scan {
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long, short = 'b')]
        block: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 预览 Markdown 或 Mermaid 图表（默认 Rex 右侧分屏内嵌，支持 split|float|window）
    View {
        #[command(subcommand)]
        kind: ViewCommands,
    },
    /// 内部单例原生预览窗口进程
    #[command(name = "preview-window")]
    PreviewWindow,
    /// 内部 Rex 窗格内嵌渲染进程（由 split / float 模式自动启动）
    #[command(name = "embed-view")]
    EmbedView {
        #[command(subcommand)]
        kind: EmbedViewCommands,
    },
    /// 运行或管理 macOS Cmd+Click 与悬停高亮伴侣（默认前台运行）
    Companion {
        /// 幂等确保唯一 companion 后台实例正在运行（带文件锁与版本校验）
        #[arg(long)]
        ensure: bool,
        /// 停止正在运行的 companion 后台实例
        #[arg(long)]
        stop: bool,
        /// 切换 companion 运行状态（运行中则停止，未运行则拉起）
        #[arg(long)]
        toggle: bool,
        /// 查询 companion 运行状态
        #[arg(long)]
        status: bool,
        #[arg(long)]
        json: bool,
    },
    /// Orca 级跨引擎 AI 对话编排、Worktree、历史搜索、Diff 批注与看板
    Hub {
        #[command(subcommand)]
        action: HubCommands,
    },
    /// 运行标准 stdio JSON-RPC 2.0 MCP Server
    Mcp,
    /// 按 Rex 标准接入本地二进制、init.lua 插件、Magpie MCP 与 Skill（不装后台守护进程）
    Install {
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        bin: bool,
        #[arg(long)]
        lua: bool,
        #[arg(long)]
        register_mcp: bool,
        #[arg(long)]
        skill: bool,
        /// 可选：生成 ~/.config/rexkit/config.toml（默认推荐直接在 ~/.config/rex/init.lua 传参）
        #[arg(long)]
        config: bool,
        /// 可选：生成 dev.rexkit.companion.plist（默认关闭，推荐用 Rex init.lua 自动保活）
        #[arg(long)]
        launch_agent: bool,
        /// 可选：配合 --launch-agent 立即加载 LaunchAgent
        #[arg(long)]
        load_agent: bool,
        #[arg(long)]
        json: bool,
    },
    /// 卸载本地安装的链接、Lua 钩子与技能文件
    Uninstall {
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        remove_config: bool,
        #[arg(long)]
        remove_data: bool,
        #[arg(long)]
        json: bool,
    },
    /// 全面环境自检（Rex CLI、辅助功能权限、编辑器、预览资产、日志目录与 MCP）
    Doctor {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliPreviewMode {
    Split,
    Float,
    Window,
}

impl From<CliPreviewMode> for PreviewMode {
    fn from(v: CliPreviewMode) -> Self {
        match v {
            CliPreviewMode::Split => PreviewMode::Split,
            CliPreviewMode::Float => PreviewMode::Float,
            CliPreviewMode::Window => PreviewMode::Window,
        }
    }
}

#[derive(Debug, Subcommand)]
enum EmbedViewCommands {
    /// 在 Rex 窗格内嵌渲染 Markdown
    Md {
        file: PathBuf,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        anchor: Option<String>,
        #[arg(long)]
        no_watch: bool,
        #[arg(long)]
        cleanup: bool,
    },
    /// 在 Rex 窗格内嵌渲染 Mermaid（Kitty Graphics Protocol）
    Mermaid {
        file: PathBuf,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        cleanup: bool,
    },
    /// 在 Rex 窗格内嵌运行 Hub 四态分诊看板 / 历史检索 TUI
    Hub {
        #[arg(long, short = 's')]
        session: Option<String>,
        /// 直接切入全引擎历史 FTS5 搜索与恢复视图
        #[arg(long)]
        history: bool,
    },
    /// 在 Rex 窗格内嵌运行彩色 Diff 查看器
    Diff {
        path: PathBuf,
        #[arg(long)]
        base: Option<String>,
        #[arg(long, alias = "target-agent")]
        target: Option<String>,
        #[arg(long)]
        title: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ViewCommands {
    /// 预览 Markdown 文件或 stdin 内容
    Md {
        file: Option<PathBuf>,
        #[arg(long)]
        stdin: bool,
        #[arg(long, value_enum)]
        mode: Option<CliPreviewMode>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long, short = 'b')]
        block: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        anchor: Option<String>,
        #[arg(long)]
        pin: bool,
        #[arg(long)]
        no_watch: bool,
        #[arg(long)]
        json: bool,
    },
    /// 预览 Mermaid 文件、stdin 或当前屏代码块
    Mermaid {
        file: Option<PathBuf>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        from_screen: bool,
        #[arg(long, value_enum)]
        mode: Option<CliPreviewMode>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long, short = 'b')]
        block: Option<String>,
        /// 当 --from-screen 匹配多块时指定索引（从 0 开始）
        #[arg(long, default_value_t = 0)]
        index: usize,
        /// 仅列出从屏幕提取到的 Mermaid 代码块，不打开窗口
        #[arg(long)]
        list: bool,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        pin: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliInspectDepth {
    Summary,
    #[value(name = "recent_turns")]
    RecentTurns,
    Errors,
    #[value(name = "raw_screen")]
    RawScreen,
}

impl From<CliInspectDepth> for InspectDepth {
    fn from(v: CliInspectDepth) -> Self {
        match v {
            CliInspectDepth::Summary => InspectDepth::Summary,
            CliInspectDepth::RecentTurns => InspectDepth::RecentTurns,
            CliInspectDepth::Errors => InspectDepth::Errors,
            CliInspectDepth::RawScreen => InspectDepth::RawScreen,
        }
    }
}

#[derive(Debug, Subcommand)]
enum RunCommands {
    /// 创建编排 Run 命名空间（默认自动绑定当前 Rex 窗格为协调者）
    Create {
        #[arg(long)]
        objective: String,
        /// 可选：显式指定协调者 Rex block ID（默认自动从 rex whoami 捕获）
        #[arg(long)]
        coordinator: Option<String>,
        /// 可选：显式指定协调者 Rex session ID
        #[arg(long)]
        coordinator_session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 列出全部编排 Run
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// 查看指定 Run 详情（含 Tasks / Dispatches / Open Gates）
    Show {
        run_id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum TaskCommands {
    /// 创建任务（支持 --depends-on 声明 DAG 依赖）
    Create {
        #[arg(long)]
        run: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        spec: String,
        #[arg(long, value_delimiter = ',')]
        depends_on: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// 列出任务
    Ls {
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 更新任务注记、状态或产出
    Update {
        task_id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        result: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum WorkerCommands {
    /// 为指定 Task 启动隔离 Worker（自动注入标准 Preamble）
    Start {
        #[arg(long)]
        task: String,
        #[arg(long, default_value = "claude")]
        agent: String,
        /// Worktree 模式：new | current | <path>
        #[arg(long)]
        worktree: Option<String>,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        branch_from: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long, short = 's')]
        session: Option<String>,
        /// 可选目标 Rex 主机名（如 devbox-nl；缺省为本机 local）
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// 权威回报任务完成（严格校验 dispatch_id、自动解锁下游 DAG 任务并默认推醒总控）
    Done {
        #[arg(long)]
        task: String,
        #[arg(long)]
        dispatch: String,
        #[arg(long, default_value = "succeeded")]
        outcome: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long, value_delimiter = ',')]
        files: Vec<String>,
        /// 不自动向 Run 协调者发送唤醒消息
        #[arg(long)]
        no_wake: bool,
        #[arg(long)]
        json: bool,
    },
    /// 查看指定 Dispatch 详情
    Show {
        dispatch_id: String,
        #[arg(long)]
        json: bool,
    },
    /// 读取 Worker 输出（活跃读实时屏，释放后读 SQLite 归档）
    Read {
        dispatch_id: String,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// 归档输出到 SQLite 并关闭 Rex 窗格释放资源
    Release {
        dispatch_id: String,
        #[arg(long)]
        json: bool,
    },
    /// 重试指定 Dispatch
    Retry {
        dispatch_id: String,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 停止运行中的 Worker
    Stop {
        dispatch_id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum MailCommands {
    /// 发送结构化持久化邮件（支持 @all/@idle/@claude/@codex/@agy/@worktree:<p>/run:<id>/dispatch:<id>/block:<id>）
    Send {
        #[arg(long)]
        to: String,
        #[arg(long, default_value = "")]
        subject: String,
        #[arg(long)]
        body: String,
        #[arg(long = "type")]
        msg_type: Option<String>,
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        dispatch: Option<String>,
        #[arg(long)]
        wake: bool,
        #[arg(long)]
        json: bool,
    },
    /// FIFO 拉取邮件。已启用调度台时只读，显式 receive 和 process。未启用时 --peek 避免标记已读。
    Check {
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        peek: bool,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 0)]
        wait: u64,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum GateCommands {
    /// 创建显式决策门（阻塞指定任务）
    Create {
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        dispatch: Option<String>,
        #[arg(long)]
        question: String,
        #[arg(long, value_delimiter = ',')]
        options: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// 决议并放行决策门（首次决议锁定，冲突返回 conflict）
    Resolve {
        gate_id: String,
        #[arg(long)]
        resolution: String,
        #[arg(long)]
        by: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 列出决策门
    Ls {
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum WtCommands {
    /// 创建隔离 Git Worktree（支持 .worktreeinclude 与共享目录链接）
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        spawn: bool,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 列出仓库 Worktree、脏文件数、活跃窗格与 Checkpoint
    Ls {
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// 清理指定 Worktree
    Clean {
        path: PathBuf,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        delete_branch: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum DiffNoteCommands {
    /// 添加单行或范围 Diff 行级批注
    Add {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        file: String,
        #[arg(long)]
        start: usize,
        #[arg(long)]
        end: Option<usize>,
        #[arg(long)]
        comment: String,
        #[arg(long)]
        json: bool,
    },
    /// 标记批注已解决或重新打开
    Resolve {
        id: i64,
        #[arg(long)]
        reopen: bool,
        #[arg(long)]
        json: bool,
    },
    /// 清空仓库批注
    Clear {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        resolved_only: bool,
        #[arg(long)]
        json: bool,
    },
    /// 打包全部未解决批注一次性发送给目标 Agent
    Send {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        target: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        resolve_after_send: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HubCommands {
    /// 本机调度台。board / screen / display / who / roles / snapshot / log / identify / attach / detach / init / register / ack / create / adopt / start / note / wait / offer / claim / submit / reject / accept / published / verify / pause / resume / prepare / ready / switch / cancel / rebind / recover / seal
    Desk {
        #[arg(default_value = "board")]
        action: String,
        /// 可选位置参数（如 `rexkit hub desk rebind <角色名>`）
        target: Option<String>,
        /// 操作参数。用 - 从标准输入读 JSON 对象
        #[arg(long, conflicts_with = "file")]
        data: Option<String>,
        /// 从本机文件读取 JSON 对象
        #[arg(long)]
        file: Option<PathBuf>,
        /// 在内存副本上预演，不写真实任务、目录或窗口
        #[arg(long)]
        preview: bool,
        #[arg(long)]
        json: bool,
    },
    /// 检查或修复纳管范围文件 scope.json（check | repair）
    Scope {
        #[arg(value_parser = ["check", "repair"], default_value = "check")]
        action: String,
        /// 只显示将要写回的结果
        #[arg(long)]
        preview: bool,
    },
    /// 预先信任工作目录，避免新窗口停在引擎的信任提示
    Trust {
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        #[arg(long, default_value = "claude")]
        engine: String,
    },
    /// 编排 Run 管理（create | ls | show）
    Run {
        #[command(subcommand)]
        cmd: RunCommands,
    },
    /// 编排 Task DAG 管理（create | ls | update）
    Task {
        #[command(subcommand)]
        cmd: TaskCommands,
    },
    /// 编排 Worker 生命周期与归档（start | done | show | read | release | retry | stop）
    Worker {
        #[command(subcommand)]
        cmd: WorkerCommands,
    },
    /// 结构化持久化邮箱（send | check）
    Mail {
        #[command(subcommand)]
        cmd: MailCommands,
    },
    /// Worker 发起阻塞提问（自动建 Gate 并默认推醒总控，支持 --wait）
    Ask {
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        dispatch: Option<String>,
        #[arg(long)]
        question: String,
        #[arg(long, value_delimiter = ',')]
        options: Vec<String>,
        #[arg(long, default_value_t = 0)]
        wait: u64,
        /// 不自动向 Run 协调者发送唤醒消息
        #[arg(long)]
        no_wake: bool,
        #[arg(long)]
        json: bool,
    },
    /// 显式决策门（create | resolve | ls）
    Gate {
        #[command(subcommand)]
        cmd: GateCommands,
    },
    /// Git Worktree 隔离管理（create | ls | clean）
    Wt {
        #[command(subcommand)]
        cmd: WtCommands,
    },
    /// 读取或设置当前 Worktree 的结构化 Checkpoint
    Checkpoint {
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        by: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 全引擎历史会话 SQLite FTS5 全文检索
    Search {
        query: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        no_refresh: bool,
        #[arg(long)]
        json: bool,
    },
    /// 在 Rex 中按原目录一键恢复任意历史对话
    Resume {
        session_id: String,
        #[arg(long)]
        in_split: bool,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 打开 AI Diff 审阅视图或输出结构化 Diff JSON
    Diff {
        target: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long, value_enum)]
        mode: Option<CliPreviewMode>,
        #[arg(long)]
        target_agent: Option<String>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long, short = 'b')]
        block: Option<String>,
        #[arg(long)]
        pin: bool,
        #[arg(long)]
        json: bool,
    },
    /// 管理与批量发送 AI Diff 行级批注（add | resolve | clear | send）
    #[command(name = "diff-note")]
    DiffNote {
        #[command(subcommand)]
        cmd: DiffNoteCommands,
    },
    /// 列出全部活跃对话状态表（含四态分诊与检查点）
    Ls {
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        engine: Option<String>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        exclude_shell: bool,
        /// 指定要查询的 Rex 主机名（如 devbox-nl；缺省为本机 local）
        #[arg(long)]
        host: Option<String>,
        /// 聚合查询本机及全部已知远端 Rex 主机
        #[arg(long)]
        all_hosts: bool,
        #[arg(long)]
        json: bool,
    },
    /// 按需深度检查指定对话
    Inspect {
        target: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        /// 指定目标所在的 Rex 主机名（如 devbox-nl）
        #[arg(long)]
        host: Option<String>,
        #[arg(long, value_enum, default_value_t = CliInspectDepth::Summary)]
        depth: CliInspectDepth,
        #[arg(long)]
        turns: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// 列出或按严格白名单自动处理待确认命令弹窗
    Approvals {
        #[arg(long, short = 's')]
        session: Option<String>,
        /// 按严格白名单自动放行 SafeWhitelist 弹窗（高危与未知命令仍拦截/待审）
        #[arg(long)]
        auto: bool,
        /// 遇到需审阅或高危弹窗时自动唤醒指定协调者（label 或 block_id）
        #[arg(long)]
        wake_coordinator: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 审批放行指定对话的待确认命令（高危命令默认硬拒绝，需 --force）
    Approve {
        target: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        actor: Option<String>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 取消指定对话的待确认弹窗，并可选发送替代命令建议
    Deny {
        target: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        actor: Option<String>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 查看审批与拦截审计日志
    #[command(name = "approval-log")]
    ApprovalLog {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// 一键全局巡视异常、空闲与用户插话
    Patrol {
        #[arg(long, short = 's')]
        session: Option<String>,
        /// 指定要巡视的 Rex 主机名（如 devbox-nl）
        #[arg(long)]
        host: Option<String>,
        /// 聚合巡视本机及全部已知远端 Rex 主机
        #[arg(long)]
        all_hosts: bool,
        #[arg(long, default_value = "patrol")]
        consumer: String,
        #[arg(long)]
        advance: bool,
        #[arg(long)]
        auto_approve: bool,
        #[arg(long)]
        json: bool,
    },
    /// 按游标拉取插话线索和日志断档，不能据此授予操作权限
    Interventions {
        #[arg(long, default_value = "default")]
        consumer: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        advance: bool,
        #[arg(long)]
        json: bool,
    },
    /// 原子发送消息（含确认框与用户输入草稿保护及投递回执）
    Tell {
        target: String,
        message: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        /// 指定目标所在的 Rex 主机名（如 devbox-nl；未传时按角色/缓存自动路由）
        #[arg(long)]
        host: Option<String>,
        #[arg(long, default_value_t = 0)]
        wait_approval: u64,
        /// 目标输入框有用户未提交草稿时最多礼貌等待秒数（默认 15s）
        #[arg(long, default_value_t = 15)]
        wait_typing: u64,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// 标准化派活（支持任务文件或内联任务、swarm 与自动回报约定）
    Dispatch {
        target: String,
        #[arg(long)]
        task_file: Option<PathBuf>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long, short = 's')]
        session: Option<String>,
        /// 指定目标所在的 Rex 主机名（如 devbox-nl；未传时按角色/缓存自动路由）
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        swarm: bool,
        #[arg(long)]
        reply_file: Option<PathBuf>,
        #[arg(long, default_value_t = 0)]
        wait_approval: u64,
        /// 目标输入框有用户未提交草稿时最多礼貌等待秒数（默认 15s）
        #[arg(long, default_value_t = 15)]
        wait_typing: u64,
        #[arg(long)]
        json: bool,
    },
    /// 在指定目录按引擎启动新对话标签
    Spawn {
        label: String,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long, default_value = "claude")]
        engine: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        /// 指定启动对话的 Rex 主机名（如 devbox-nl）
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        task_file: Option<PathBuf>,
        /// 恢复已有引擎会话，填会话 ID
        #[arg(long)]
        resume: Option<String>,
        #[arg(long)]
        focus: bool,
        #[arg(long)]
        json: bool,
    },
    /// 重启指定对话
    Restart {
        target: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        engine: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        task_file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// 安全关闭指定对话
    Close {
        target: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// 将多个对话合并到同一标签分屏
    Group {
        #[arg(required = true, num_args = 2..)]
        targets: Vec<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 将指定对话拆出为独立标签
    Ungroup {
        target: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 重新分组对话
    Regroup {
        #[arg(required = true, num_args = 2..)]
        targets: Vec<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 整理会话内标签顺序
    Sort {
        order: Vec<String>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 事件驱动等待对话状态变化或新用户插话
    Wait {
        #[arg(long, value_delimiter = ',')]
        targets: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        states: Vec<String>,
        #[arg(long)]
        interventions: bool,
        #[arg(long, default_value = "default")]
        consumer: String,
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        #[arg(long)]
        json: bool,
    },
    /// 聚焦到指定对话标签
    Focus {
        target: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        /// 指定目标所在的 Rex 主机名（如 devbox-nl）
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 列出已知 Rex 主机与能力标签，或为指定主机设置能力标签
    Hosts {
        /// 与 --set-caps 配合指定目标主机名
        #[arg(long)]
        host: Option<String>,
        /// 为 --host 设置逗号分隔的能力标签（如 linux-96c,docker）
        #[arg(long, value_delimiter = ',')]
        set_caps: Option<Vec<String>>,
        /// 可选主机备注
        #[arg(long)]
        notes: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 启动本机权威 Hub HTTP/JSON 服务（仅绑定 localhost，配合 `tailscale serve --bg --https=7298`）
    Serve {
        #[arg(long, default_value = "127.0.0.1:7298")]
        listen: String,
        /// 可选：允许访问的 Tailscale-User-Login 白名单（逗号分隔）
        #[arg(long, value_delimiter = ',')]
        allow_login: Vec<String>,
    },
    /// 打开实时四态分诊对话态势看板（默认 Rex 内嵌分屏，支持 --mode split|float|window）
    Dashboard {
        #[arg(long, value_enum)]
        mode: Option<CliPreviewMode>,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long, short = 'b')]
        block: Option<String>,
        #[arg(long)]
        pin: bool,
        #[arg(long)]
        json: bool,
    },
    /// 显式运行 Hub 事件同步守护进程
    Daemon {
        #[arg(long)]
        interval: Option<u64>,
    },
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn resolve_session_and_block(
    rex: &RexClient,
    session: Option<&str>,
    block: Option<&str>,
) -> Result<(String, String)> {
    let env_session = std::env::var("REX_SESSION").ok().filter(|s| !s.is_empty());
    let env_block = std::env::var("REX_BLOCK").ok().filter(|s| !s.is_empty());
    let mut sid = session.map(str::to_string).or(env_session);
    let mut bid = block.map(str::to_string).or(env_block);

    if sid.is_none() || bid.is_none() {
        if let Ok(w) = rex.whoami() {
            if sid.is_none() {
                sid = w.session_id;
            }
            if bid.is_none() {
                bid = w.block_id;
            }
        }
    }
    match (sid, bid) {
        (Some(s), Some(b)) => Ok((s, b)),
        _ => Err(anyhow!(
            "无法确定当前 Rex session/block，请传入 --session 与 --block 或在 Rex 终端内运行"
        )),
    }
}

fn build_resolve_context(
    cwd: Option<PathBuf>,
    session: Option<&str>,
    block: Option<&str>,
) -> ResolveContext {
    if let Some(dir) = cwd {
        return ResolveContext::from_cwd(dir);
    }
    let rex = RexClient::new();
    if let Ok((sid, bid)) = resolve_session_and_block(&rex, session, block)
        && let Ok(ctx) = rex.resolve_block_context(&sid, &bid)
    {
        return ResolveContext::from(ctx);
    }
    ResolveContext::from_cwd(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn resolve_diff_target_path(
    target: Option<&str>,
    session: Option<&str>,
    block: Option<&str>,
) -> PathBuf {
    if let Some(t) = target {
        let p = PathBuf::from(t);
        if p.exists() {
            return std::fs::canonicalize(&p).unwrap_or(p);
        }
    }
    let rex = RexClient::new();
    if let Ok((sid, bid)) = resolve_session_and_block(&rex, session, block)
        && let Ok(ctx) = rex.resolve_block_context(&sid, &bid)
        && let Some(cwd) = ctx.git_root.or(ctx.primary_cwd)
    {
        return cwd;
    }
    if let Ok(blocks) = rex.list_all_blocks() {
        if let Some(b) = blocks
            .iter()
            .find(|b| b.is_active_window && b.is_focused)
            .or_else(|| blocks.iter().find(|b| b.is_active_window))
            && let Ok(ctx) = rex.resolve_block_context(&b.session_id, &b.block_id)
            && let Some(cwd) = ctx.git_root.or(ctx.primary_cwd)
        {
            return cwd;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn read_all_stdin() -> Result<String> {
    let mut buf = String::new();
    io::stdin().read_to_string(&mut buf)?;
    Ok(buf)
}

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();
}

fn main() -> Result<()> {
    init_tracing();
    let cli = Cli::parse();
    let cfg = Config::load()?;

    match cli.command {
        Commands::Open {
            target,
            cwd,
            session,
            block,
            alt,
            dry_run,
            json: as_json,
        } => {
            let ctx = build_resolve_context(cwd, session.as_deref(), block.as_deref());
            match rexkit::opener::resolve_input(&target, &ctx) {
                Some(HitTarget::Path(resolved)) => {
                    let outcome = rexkit::opener::dispatch_target_in_context(
                        &resolved,
                        alt,
                        &cfg,
                        session.as_deref(),
                        block.as_deref(),
                        dry_run,
                    )?;
                    if as_json {
                        print_json(&json!({
                            "matched": "path",
                            "dry_run": dry_run,
                            "resolved": resolved,
                            "outcome": outcome,
                        }))?;
                    } else {
                        println!(
                            "{} -> {} [{}]",
                            resolved.display, outcome.target, outcome.action
                        );
                    }
                }
                Some(HitTarget::PassthroughUrl(url)) => {
                    if as_json {
                        print_json(&json!({
                            "matched": "passthrough_url",
                            "dry_run": dry_run,
                            "url": url,
                        }))?;
                    } else {
                        println!("passthrough: {url}");
                    }
                }
                Some(HitTarget::Mermaid { code, title, .. }) => {
                    if dry_run {
                        if as_json {
                            print_json(&json!({
                                "matched": "mermaid",
                                "dry_run": true,
                                "title": title,
                                "bytes": code.len(),
                            }))?;
                        } else {
                            println!("mermaid ({} bytes)", code.len());
                        }
                    } else {
                        let res = rexkit::preview::open_mermaid_with_opts(
                            &code,
                            PreviewOpenOptions {
                                title,
                                session_id: session,
                                block_id: block,
                                ..Default::default()
                            },
                            &cfg,
                        )?;
                        if as_json {
                            print_json(&res)?;
                        } else {
                            println!("preview mermaid: tab={} mode={}", res.tab_id, res.mode);
                        }
                    }
                }
                Some(HitTarget::MissingPath(missing)) => {
                    if let Some(outcome) = rexkit::opener::dispatch_missing_path_in_context(
                        &missing,
                        alt,
                        &cfg,
                        session.as_deref(),
                        block.as_deref(),
                        dry_run,
                    )? {
                        if as_json {
                            print_json(&json!({
                                "matched": "remote_path",
                                "dry_run": dry_run,
                                "missing": missing,
                                "outcome": outcome,
                            }))?;
                        } else {
                            println!(
                                "{} -> {} [{}]",
                                missing.display, outcome.target, outcome.action
                            );
                        }
                    } else {
                        return Err(anyhow!("路径不存在：{}", missing.display));
                    }
                }
                None => {
                    let missing = rexkit::opener::resolve_missing_absolute_input(&target, &ctx);
                    if let Some(missing) = missing
                        && let Some(outcome) = rexkit::opener::dispatch_missing_path_in_context(
                            &missing,
                            alt,
                            &cfg,
                            session.as_deref(),
                            block.as_deref(),
                            dry_run,
                        )?
                    {
                        if as_json {
                            print_json(&json!({
                                "matched": "remote_path",
                                "dry_run": dry_run,
                                "missing": missing,
                                "outcome": outcome,
                            }))?;
                        } else {
                            println!(
                                "{} -> {} [{}]",
                                missing.display, outcome.target, outcome.action
                            );
                        }
                    } else {
                        return Err(anyhow!("未识别到有效路径：{target}"));
                    }
                }
            }
        }
        Commands::Scan {
            session,
            block,
            json: as_json,
        } => {
            let rex = RexClient::new();
            let (sid, bid) = resolve_session_and_block(&rex, session.as_deref(), block.as_deref())?;
            let text = rex.terminal_format(&sid, &bid, true, true, false)?;
            let ctx = rex
                .resolve_block_context(&sid, &bid)
                .map(ResolveContext::from)
                .unwrap_or_else(|_| {
                    ResolveContext::from_cwd(
                        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                    )
                });
            let paths = rexkit::opener::scan_paths(&text, &ctx);
            if as_json {
                print_json(&paths)?;
            } else {
                for p in &paths {
                    println!("[{:?}] {} -> {}", p.kind, p.display, p.path.display());
                }
            }
        }
        Commands::View { kind } => match kind {
            ViewCommands::Md {
                file,
                stdin,
                mode,
                session,
                block,
                title,
                anchor,
                pin,
                no_watch,
                json: as_json,
            } => {
                let effective_pin = pin || cfg.preview.always_on_top;
                let preview_mode = mode.map(Into::into);
                let req = if stdin || file.is_none() {
                    let content = read_all_stdin()?;
                    PreviewRequest::MarkdownContent {
                        content,
                        title: title.unwrap_or_else(|| "Markdown (stdin)".into()),
                        pin: effective_pin,
                        mode: preview_mode,
                        session_id: session,
                        block_id: block,
                    }
                } else {
                    let path = file.expect("checked");
                    let abs = std::fs::canonicalize(&path).unwrap_or(path);
                    PreviewRequest::MarkdownFile {
                        path: abs,
                        anchor,
                        title,
                        watch: !no_watch && cfg.preview.watch_files,
                        pin: effective_pin,
                        mode: preview_mode,
                        session_id: session,
                        block_id: block,
                    }
                };
                let res = rexkit::preview::open_request(req, &cfg)?;
                if as_json {
                    print_json(&res)?;
                } else {
                    println!(
                        "opened markdown preview (tab={}, mode={})",
                        res.tab_id, res.mode
                    );
                }
            }
            ViewCommands::Mermaid {
                file,
                stdin,
                from_screen,
                mode,
                session,
                block,
                index,
                list,
                title,
                pin,
                json: as_json,
            } => {
                let preview_mode = mode.map(Into::into);
                if from_screen {
                    let rex = RexClient::new();
                    let (sid, bid) =
                        resolve_session_and_block(&rex, session.as_deref(), block.as_deref())?;
                    let text = rex.terminal_format(&sid, &bid, true, true, false)?;
                    let blocks = rexkit::opener::extract_mermaid_blocks(&text);
                    if list {
                        if as_json {
                            print_json(&blocks)?;
                        } else {
                            for (i, b) in blocks.iter().enumerate() {
                                let first = b.lines().next().unwrap_or("");
                                println!("#{i}: {first}");
                            }
                        }
                        return Ok(());
                    }
                    let code = blocks
                        .get(index)
                        .cloned()
                        .ok_or_else(|| anyhow!("当前屏幕未找到索引为 {index} 的 Mermaid 代码块"))?;
                    let res = rexkit::preview::open_request(
                        PreviewRequest::Mermaid {
                            code,
                            title: title.unwrap_or_else(|| format!("Mermaid #{}", index + 1)),
                            pin: pin || cfg.preview.always_on_top,
                            mode: preview_mode,
                            session_id: Some(sid),
                            block_id: Some(bid),
                        },
                        &cfg,
                    )?;
                    if as_json {
                        print_json(&res)?;
                    } else {
                        println!(
                            "opened mermaid preview (tab={}, mode={})",
                            res.tab_id, res.mode
                        );
                    }
                } else {
                    let code = if stdin || file.is_none() {
                        read_all_stdin()?
                    } else {
                        let p = file.expect("checked");
                        std::fs::read_to_string(&p)
                            .with_context(|| format!("failed to read {}", p.display()))?
                    };
                    let res = rexkit::preview::open_request(
                        PreviewRequest::Mermaid {
                            code,
                            title: title.unwrap_or_else(|| "Mermaid Diagram".into()),
                            pin: pin || cfg.preview.always_on_top,
                            mode: preview_mode,
                            session_id: session,
                            block_id: block,
                        },
                        &cfg,
                    )?;
                    if as_json {
                        print_json(&res)?;
                    } else {
                        println!(
                            "opened mermaid preview (tab={}, mode={})",
                            res.tab_id, res.mode
                        );
                    }
                }
            }
        },
        Commands::PreviewWindow => {
            rexkit::preview::run_preview_window(cfg)?;
        }
        Commands::EmbedView { kind } => match kind {
            EmbedViewCommands::Md {
                file,
                title,
                anchor,
                no_watch,
                cleanup,
            } => {
                let watch = !no_watch && cfg.preview.watch_files;
                rexkit::preview::run_embed_markdown(file, title, anchor, watch, cleanup, cfg)?;
            }
            EmbedViewCommands::Mermaid {
                file,
                title,
                cleanup,
            } => {
                rexkit::preview::run_embed_mermaid(file, title, cleanup, cfg)?;
            }
            EmbedViewCommands::Hub { session, history } => {
                rexkit::preview::run_embed_hub_with_view(session, history, cfg)?;
            }
            EmbedViewCommands::Diff {
                path,
                base,
                target,
                title,
            } => {
                rexkit::preview::run_embed_diff(path, base, target, title, cfg)?;
            }
        },
        Commands::Companion {
            ensure,
            stop,
            toggle,
            status,
            json: as_json,
        } => {
            if ensure {
                let st = rexkit::companion::ensure_companion_running(&cfg)?;
                if as_json {
                    print_json(&st)?;
                } else {
                    println!(
                        "companion: {} (running={}, pid={})",
                        st.action,
                        st.running,
                        st.pid
                            .map(|p| p.to_string())
                            .unwrap_or_else(|| "-".into())
                    );
                }
            } else if stop {
                let st = rexkit::companion::stop_companion()?;
                if as_json {
                    print_json(&st)?;
                } else {
                    println!("companion: {} (running={})", st.action, st.running);
                }
            } else if toggle {
                let st = rexkit::companion::toggle_companion(&cfg)?;
                if as_json {
                    print_json(&st)?;
                } else {
                    println!(
                        "companion: {} (running={}, pid={})",
                        st.action,
                        st.running,
                        st.pid
                            .map(|p| p.to_string())
                            .unwrap_or_else(|| "-".into())
                    );
                }
            } else if status {
                let st = rexkit::companion::companion_status()?;
                if as_json {
                    print_json(&st)?;
                } else {
                    println!(
                        "companion: {} (running={}, pid={})",
                        st.action,
                        st.running,
                        st.pid
                            .map(|p| p.to_string())
                            .unwrap_or_else(|| "-".into())
                    );
                }
            } else {
                rexkit::companion::run_companion(cfg)?;
            }
        }
        Commands::Hub { action } => {
            run_hub_command(action, cfg)?;
        }
        Commands::Mcp => {
            rexkit::mcp::run_stdio_server(cfg)?;
        }
        Commands::Install {
            apply,
            bin,
            lua,
            register_mcp,
            skill,
            config,
            launch_agent,
            load_agent,
            json: as_json,
        } => {
            let report = rexkit::install::run_install(&InstallOptions {
                apply,
                bin,
                lua,
                register_mcp,
                skill,
                config,
                launch_agent,
                load_agent,
            })?;
            if as_json {
                print_json(&report)?;
            } else {
                println!(
                    "rexkit install ({})",
                    if report.applied { "applied" } else { "plan" }
                );
                for s in &report.steps {
                    println!("  [{}] {}: {}", s.status, s.name, s.detail);
                }
                if !report.next_steps.is_empty() {
                    println!("\n下一步：");
                    for n in &report.next_steps {
                        println!("  - {n}");
                    }
                }
            }
        }
        Commands::Uninstall {
            apply,
            remove_config,
            remove_data,
            json: as_json,
        } => {
            let report = rexkit::install::run_uninstall(&UninstallOptions {
                apply,
                remove_config,
                remove_data,
            })?;
            if as_json {
                print_json(&report)?;
            } else {
                println!(
                    "rexkit uninstall ({})",
                    if report.applied { "applied" } else { "plan" }
                );
                for s in &report.steps {
                    println!("  [{}] {}: {}", s.status, s.name, s.detail);
                }
            }
        }
        Commands::Doctor { json: as_json } => {
            let report = rexkit::install::run_doctor()?;
            if as_json {
                print_json(&report)?;
            } else {
                println!(
                    "rexkit doctor: {}",
                    if report.ok { "PASS" } else { "ISSUES FOUND" }
                );
                for c in &report.checks {
                    println!("  [{}] {}: {}", c.status.to_uppercase(), c.name, c.detail);
                    if let Some(hint) = &c.hint {
                        println!("      hint: {hint}");
                    }
                }
            }
        }
    }

    Ok(())
}

fn run_hub_command(action: HubCommands, cfg: Config) -> Result<()> {
    match action {
        HubCommands::Dashboard {
            mode,
            session,
            block,
            pin,
            json: as_json,
        } => {
            let res = rexkit::preview::open_request(
                PreviewRequest::HubDashboard {
                    pin: pin || cfg.preview.always_on_top,
                    mode: mode.map(Into::into),
                    session_id: session,
                    block_id: block,
                },
                &cfg,
            )?;
            if as_json {
                print_json(&res)?;
            } else {
                println!(
                    "opened hub dashboard (tab={}, mode={})",
                    res.tab_id, res.mode
                );
            }
            return Ok(());
        }
        HubCommands::Diff {
            target,
            base,
            mode,
            target_agent,
            session,
            block,
            pin,
            json: as_json,
        } => {
            if as_json && mode.is_none() {
                let svc = HubService::new(cfg)?;
                let target_str = target.unwrap_or_else(|| {
                    resolve_diff_target_path(None, session.as_deref(), block.as_deref())
                        .display()
                        .to_string()
                });
                let snap = svc.diff_collect(&target_str, base.as_deref())?;
                print_json(&snap)?;
                return Ok(());
            }
            let path =
                resolve_diff_target_path(target.as_deref(), session.as_deref(), block.as_deref());
            let title = path
                .file_name()
                .map(|n| format!("Diff: {}", n.to_string_lossy()));
            let res = rexkit::preview::open_request(
                PreviewRequest::DiffReview {
                    path,
                    base_ref: base,
                    target_agent,
                    title,
                    pin: pin || cfg.preview.always_on_top,
                    mode: mode.map(Into::into),
                    session_id: session,
                    block_id: block,
                },
                &cfg,
            )?;
            if as_json {
                print_json(&res)?;
            } else {
                println!(
                    "opened diff review (tab={}, mode={})",
                    res.tab_id, res.mode
                );
            }
            return Ok(());
        }
        HubCommands::Daemon { interval } => {
            let mut daemon_cfg = cfg;
            if let Some(secs) = interval {
                daemon_cfg.hub.poll_interval_secs = secs;
            }
            let svc = HubService::new(daemon_cfg)?;
            return svc.run_daemon();
        }
        HubCommands::Serve {
            listen,
            allow_login,
        } => {
            let svc = HubService::new_local(cfg)?;
            let mut allowed_logins = allow_login;
            if allowed_logins.is_empty()
                && let Ok(env_logins) = std::env::var("REXKIT_HUB_ALLOWED_LOGINS")
            {
                allowed_logins = env_logins
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect();
            }
            return run_hub_server(
                svc,
                HubServerOptions {
                    listen,
                    allowed_logins,
                },
            );
        }
        HubCommands::Scope { action, preview } => {
            let report = if action == "repair" {
                rexkit::hub::scope_file::repair(preview)?
            } else {
                rexkit::hub::scope_file::check()?
            };
            return print_json(&report);
        }
        HubCommands::Trust { dirs, engine } => {
            let engine: rexkit::hub::Engine = engine.parse()?;
            for dir in dirs {
                rexkit::hub::trust::ensure_trusted(engine, &dir)?;
                println!("已信任 {}", dir.display());
            }
            return Ok(());
        }
        _ => {}
    }

    if !matches!(&action, HubCommands::Desk { action, .. } if action == "screen")
        && let Ok(policy) = rexkit::hub::scope::Scope::load()
        && !policy.issues().is_empty()
    {
        for issue in policy.issues() {
            eprintln!("{issue}");
        }
        eprintln!("其余条目照常生效。修正后可用 rexkit hub scope check 核对，或运行 rexkit hub scope repair 写回有效内容");
    }
    let svc = HubService::new(cfg)?;
    match action {
        HubCommands::Scope { .. } | HubCommands::Trust { .. } => unreachable!(),
        HubCommands::Desk {action,target,data,file,preview,json:as_json} => {
            if action=="screen" {
                anyhow::ensure!(!preview && !as_json && data.is_none() && file.is_none() && target.is_none(),"screen 仅用于交互界面");
                return svc.desk_screen();
            }
            let payload = match (data.as_deref(), file) {
                (_,Some(p)) => std::fs::read_to_string(p)?,
                (Some("-"),_) => read_all_stdin()?,
                (Some(s),_) => s.to_owned(),
                _ => "{}".to_owned(),
            };
            let mut val: Value = serde_json::from_str(&payload)?;
            if let Some(pos_target) = target
                && let Some(obj) = val.as_object_mut()
                && !obj.contains_key("name")
            {
                obj.insert("name".to_string(), Value::String(pos_target));
            }
            let result = svc.desk(&action, val, preview)?;
            if !as_json && action=="board" && result["enabled"]==true {
                print!("{}",rexkit::hub::desk::render_board(&result));
            } else {
                print_json(&result)?;
            }
        }
        HubCommands::Run { cmd } => match cmd {
            RunCommands::Create {
                objective,
                coordinator,
                coordinator_session,
                json: as_json,
            } => {
                let res = svc.run_create(RunCreateRequest {
                    objective,
                    coordinator_block_id: coordinator,
                    coordinator_session_id: coordinator_session,
                })?;
                if as_json {
                    print_json(&res)?;
                } else {
                    println!("{} [{}] {}", res.id, res.status, res.summary);
                    if let Some(next) = res.next_command {
                        println!("next: {next}");
                    }
                }
            }
            RunCommands::Ls { json: _ } => {
                print_json(&svc.run_list()?)?;
            }
            RunCommands::Show { run_id, json: _ } => {
                print_json(&svc.run_show(&run_id)?)?;
            }
        },
        HubCommands::Task { cmd } => match cmd {
            TaskCommands::Create {
                run,
                title,
                spec,
                depends_on,
                json: as_json,
            } => {
                let res = svc.task_create(TaskCreateRequest {
                    run_id: run,
                    title,
                    spec,
                    depends_on,
                })?;
                if as_json {
                    print_json(&res)?;
                } else {
                    println!("{} [{}] {}", res.id, res.status, res.summary);
                    if let Some(next) = res.next_command {
                        println!("next: {next}");
                    }
                }
            }
            TaskCommands::Ls { run, json: _ } => {
                print_json(&svc.task_list(run.as_deref())?)?;
            }
            TaskCommands::Update {
                task_id,
                note,
                status,
                result,
                json: _,
            } => {
                let result_val = result.map(|raw| {
                    serde_json::from_str::<Value>(&raw).unwrap_or(Value::String(raw))
                });
                let res = svc.task_update(TaskUpdateRequest {
                    task_id,
                    note,
                    status,
                    result: result_val,
                })?;
                print_json(&res)?;
            }
        },
        HubCommands::Worker { cmd } => match cmd {
            WorkerCommands::Start {
                task,
                agent,
                worktree,
                repo,
                branch_from,
                model,
                label,
                session,
                host,
                dry_run,
                json: as_json,
            } => {
                let res = svc.worker_start(WorkerStartRequest {
                    task_id: task,
                    agent,
                    worktree_mode: worktree,
                    repo,
                    branch_from,
                    model,
                    label,
                    session,
                    host,
                    dry_run,
                })?;
                if as_json {
                    print_json(&res)?;
                } else {
                    println!("{} [{}] {}", res.id, res.status, res.summary);
                    if let Some(next) = res.next_command {
                        println!("next: {next}");
                    }
                }
            }
            WorkerCommands::Done {
                task,
                dispatch,
                outcome,
                body,
                files,
                no_wake,
                json: _,
            } => {
                let res = svc.worker_done(WorkerDoneRequest {
                    task_id: task,
                    dispatch_id: dispatch,
                    outcome,
                    body,
                    files_modified: files,
                    wake: !no_wake,
                })?;
                print_json(&res)?;
            }
            WorkerCommands::Show {
                dispatch_id,
                json: _,
            } => {
                print_json(&svc.worker_show(&dispatch_id)?)?;
            }
            WorkerCommands::Read {
                dispatch_id,
                limit,
                json: as_json,
            } => {
                let res = svc.worker_read(&dispatch_id, limit)?;
                if as_json {
                    print_json(&res)?;
                } else {
                    println!(
                        "dispatch={} status={} source={}\n{}",
                        res.dispatch_id, res.status, res.source, res.output
                    );
                }
            }
            WorkerCommands::Release {
                dispatch_id,
                json: _,
            } => {
                print_json(&svc.worker_release(&dispatch_id)?)?;
            }
            WorkerCommands::Retry {
                dispatch_id,
                agent,
                json: _,
            } => {
                print_json(&svc.worker_retry(&dispatch_id, agent)?)?;
            }
            WorkerCommands::Stop {
                dispatch_id,
                json: _,
            } => {
                print_json(&svc.worker_stop(&dispatch_id)?)?;
            }
        },
        HubCommands::Mail { cmd } => match cmd {
            MailCommands::Send {
                to,
                subject,
                body,
                msg_type,
                run,
                from,
                task,
                dispatch,
                wake,
                json: _,
            } => {
                let res = svc.mail_send(MailSendRequest {
                    to,
                    subject,
                    body,
                    msg_type,
                    run_id: run,
                    from_addr: from,
                    task_id: task,
                    dispatch_id: dispatch,
                    wake,
                })?;
                print_json(&res)?;
            }
            MailCommands::Check {
                run,
                to,
                peek,
                all,
                wait,
                json: _,
            } => {
                let res = svc.mail_check(MailCheckRequest {
                    run_id: run,
                    to_addr: to,
                    peek,
                    all,
                    wait_secs: wait,
                })?;
                print_json(&res)?;
            }
        },
        HubCommands::Ask {
            run,
            task,
            dispatch,
            question,
            options,
            wait,
            no_wake,
            json: _,
        } => {
            let res = svc.ask(AskRequest {
                run_id: run,
                task_id: task,
                dispatch_id: dispatch,
                question,
                options,
                wait_secs: wait,
                wake: !no_wake,
            })?;
            print_json(&res)?;
        }
        HubCommands::Gate { cmd } => match cmd {
            GateCommands::Create {
                run,
                task,
                dispatch,
                question,
                options,
                json: _,
            } => {
                let res = svc.gate_create(GateCreateRequest {
                    run_id: run,
                    task_id: task,
                    dispatch_id: dispatch,
                    question,
                    options,
                })?;
                print_json(&res)?;
            }
            GateCommands::Resolve {
                gate_id,
                resolution,
                by,
                json: _,
            } => {
                let res = svc.gate_resolve(GateResolveRequest {
                    gate_id,
                    resolution,
                    resolved_by: by,
                })?;
                print_json(&res)?;
            }
            GateCommands::Ls {
                run,
                all,
                json: _,
            } => {
                print_json(&svc.gate_list(run.as_deref(), !all)?)?;
            }
        },
        HubCommands::Wt { cmd } => match cmd {
            WtCommands::Create {
                name,
                repo,
                from,
                agent,
                spawn,
                session,
                prompt,
                json: _,
            } => {
                let res = svc.wt_create(WorktreeCreateRequest {
                    repo,
                    name,
                    from_ref: from,
                    agent,
                    spawn_in_rex: spawn,
                    session,
                    prompt,
                })?;
                print_json(&res)?;
            }
            WtCommands::Ls { repo, json: _ } => {
                print_json(&svc.wt_list(repo.as_deref())?)?;
            }
            WtCommands::Clean {
                path,
                force,
                delete_branch,
                json: _,
            } => {
                let res = svc.wt_clean(WorktreeCleanRequest {
                    path,
                    force,
                    delete_branch,
                })?;
                print_json(&res)?;
            }
        },
        HubCommands::Checkpoint {
            path,
            comment,
            status,
            by,
            json: _,
        } => {
            if let Some(comment) = comment {
                let res = svc.checkpoint_set(CheckpointSetRequest {
                    path,
                    comment,
                    card_status: status,
                    updated_by: by,
                })?;
                print_json(&res)?;
            } else {
                let target = path.unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                });
                let res = svc.checkpoint_get(&target)?;
                print_json(&res)?;
            }
        }
        HubCommands::Search {
            query,
            agent,
            repo,
            limit,
            no_refresh,
            json: as_json,
        } => {
            let res = svc.history_search(HistorySearchRequest {
                query: query.unwrap_or_default(),
                agent,
                repo_filter: repo,
                limit,
                refresh: !no_refresh,
            })?;
            if as_json {
                print_json(&res)?;
            } else {
                println!(
                    "found {} sessions (indexed={}, refreshed={})",
                    res.results.len(),
                    res.indexed_total,
                    res.refreshed_files
                );
                for item in &res.results {
                    println!(
                        "  [{}] {} ({}) {} - {}",
                        item.engine,
                        item.session_id,
                        item.branch.as_deref().unwrap_or("-"),
                        item.updated_at,
                        item.first_prompt.lines().next().unwrap_or("")
                    );
                }
            }
        }
        HubCommands::Resume {
            session_id,
            in_split,
            session,
            json: _,
        } => {
            let res = svc.history_resume(HistoryResumeRequest {
                session_id,
                in_split,
                target_session: session,
            })?;
            print_json(&res)?;
        }
        HubCommands::DiffNote { cmd } => match cmd {
            DiffNoteCommands::Add {
                repo,
                file,
                start,
                end,
                comment,
                json: _,
            } => {
                let res = svc.diff_annotate_add(DiffAnnotateAddRequest {
                    repo_root: repo,
                    file_path: file,
                    start_line: start,
                    end_line: end.unwrap_or(start),
                    comment,
                })?;
                print_json(&res)?;
            }
            DiffNoteCommands::Resolve {
                id,
                reopen,
                json: _,
            } => {
                let res = svc.diff_annotate_resolve(id, !reopen)?;
                print_json(&res)?;
            }
            DiffNoteCommands::Clear {
                repo,
                resolved_only,
                json: _,
            } => {
                let count = svc.diff_annotate_clear(&repo, resolved_only)?;
                print_json(&json!({ "cleared": count }))?;
            }
            DiffNoteCommands::Send {
                repo,
                target,
                session,
                resolve_after_send,
                json: _,
            } => {
                let res = svc.diff_send_batch(DiffSendBatchRequest {
                    repo_root: repo,
                    target_agent: target,
                    session,
                    resolve_after_send,
                })?;
                print_json(&res)?;
            }
        },
        HubCommands::Ls {
            session,
            engine,
            state,
            exclude_shell,
            host,
            all_hosts,
            json: as_json,
        } => {
            let resp = svc.list(ListFilter {
                session,
                engine,
                state,
                include_shell: !exclude_shell,
                host,
                all_hosts,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                println!(
                    "{:<14} {:<11} {:<26} {:<9} {:<16} {}",
                    "HOST", "TRIAGE", "LABEL", "ENGINE", "STATE", "CWD"
                );
                for c in &resp.conversations {
                    println!(
                        "{:<14} {:<11} {:<26} {:<9} {:<16} {}",
                        c.host,
                        c.triage.as_str(),
                        c.label,
                        c.engine,
                        c.state,
                        c.cwd.as_deref().unwrap_or("-")
                    );
                }
            }
        }
        HubCommands::Inspect {
            target,
            session,
            host,
            depth,
            turns,
            json: _,
        } => {
            let resp = svc.inspect(InspectRequest {
                target,
                session,
                host,
                depth: depth.into(),
                turns,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Approvals {
            session,
            auto,
            wake_coordinator,
            json: _,
        } => {
            let resp = svc.list_or_process_approvals(ApprovalsRequest {
                session,
                auto_approve: auto,
                wake_coordinator,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Approve {
            target,
            reason,
            force,
            actor,
            session,
            json: _,
        } => {
            let resp = svc.approve_conversation(ApproveRequest {
                target,
                session,
                reason,
                force,
                actor,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Deny {
            target,
            reason,
            actor,
            session,
            json: _,
        } => {
            let resp = svc.deny_conversation(DenyRequest {
                target,
                session,
                reason,
                actor,
            })?;
            print_json(&resp)?;
        }
        HubCommands::ApprovalLog { limit, json: _ } => {
            let entries = svc.approval_log(limit)?;
            print_json(&entries)?;
        }
        HubCommands::Patrol {
            session,
            host,
            all_hosts,
            consumer,
            advance,
            auto_approve,
            json: _,
        } => {
            let resp = svc.patrol(PatrolRequest {
                session,
                host,
                all_hosts,
                consumer,
                advance_cursor: advance,
                auto_approve,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Interventions {
            consumer,
            session,
            since,
            limit,
            advance,
            json: _,
        } => {
            let resp = svc.user_interventions(InterventionsRequest {
                consumer,
                session,
                since,
                limit,
                advance_cursor: advance,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Tell {
            target,
            message,
            session,
            host,
            wait_approval,
            wait_typing,
            force,
            timeout,
            json: _,
        } => {
            let resp = svc.send(SendRequest {
                target,
                message,
                session,
                host,
                wait_approval_secs: wait_approval,
                wait_typing_secs: wait_typing,
                force,
                timeout_secs: timeout,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Dispatch {
            target,
            task_file,
            task,
            from,
            session,
            host,
            swarm,
            reply_file,
            wait_approval,
            wait_typing,
            json: _,
        } => {
            let resp = svc.dispatch(DispatchRequest {
                target,
                task_file,
                task,
                from_label: from,
                session,
                host,
                swarm,
                reply_file,
                wait_approval_secs: wait_approval,
                wait_typing_secs: wait_typing,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Spawn {
            label,
            cwd,
            engine,
            session,
            host,
            prompt,
            task_file,
            focus,
            resume,
            json: _,
        } => {
            let resp = svc.spawn(SpawnRequest {
                label,
                cwd,
                engine,
                session,
                host,
                prompt,
                task_file,
                focus,
                resume,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Restart {
            target,
            session,
            engine,
            cwd,
            prompt,
            task_file,
            json: _,
        } => {
            let resp = svc.restart(RestartRequest {
                target,
                session,
                engine,
                cwd,
                prompt,
                task_file,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Close {
            target,
            session,
            force,
            json: _,
        } => {
            let resp = svc.close(CloseRequest {
                target,
                session,
                force,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Group {
            targets,
            label,
            session,
            json: _,
        } => {
            let resp = svc.group(GroupRequest {
                targets,
                label,
                session,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Ungroup {
            target,
            session,
            json: _,
        } => {
            let resp = svc.ungroup(UngroupRequest { target, session })?;
            print_json(&resp)?;
        }
        HubCommands::Regroup {
            targets,
            label,
            session,
            json: _,
        } => {
            let resp = svc.regroup(RegroupRequest {
                targets,
                label,
                session,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Sort {
            order,
            session,
            json: _,
        } => {
            let resp = svc.sort_tabs(SortTabsRequest { order, session })?;
            print_json(&resp)?;
        }
        HubCommands::Wait {
            targets,
            states,
            interventions,
            consumer,
            timeout,
            json: _,
        } => {
            let resp = svc.wait_events(WaitEventsRequest {
                targets,
                states,
                include_interventions: interventions,
                consumer,
                timeout_secs: timeout,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Focus {
            target,
            session,
            host,
            json: _,
        } => {
            let resp = svc.focus(FocusRequest {
                target,
                session,
                host,
            })?;
            print_json(&resp)?;
        }
        HubCommands::Hosts {
            host,
            set_caps,
            notes,
            json: as_json,
        } => {
            if let Some(caps) = set_caps {
                let target_host = host.ok_or_else(|| anyhow!("使用 --set-caps 时必须指定 --host"))?;
                let rec = svc.set_host_capabilities(&target_host, &caps, notes.as_deref())?;
                print_json(&rec)?;
            } else {
                let hosts = svc.list_hosts()?;
                if as_json {
                    print_json(&hosts)?;
                } else {
                    println!(
                        "{:<24} {:<8} {:<24} {}",
                        "HOST", "LOCAL", "CAPABILITIES", "ENDPOINTS"
                    );
                    for h in &hosts {
                        println!(
                            "{:<24} {:<8} {:<24} {}",
                            h.label,
                            if h.is_local { "yes" } else { "no" },
                            if h.capabilities.is_empty() {
                                "-".to_string()
                            } else {
                                h.capabilities.join(",")
                            },
                            if h.endpoints.is_empty() {
                                "-".to_string()
                            } else {
                                h.endpoints.join(",")
                            }
                        );
                    }
                }
            }
        }
        HubCommands::Dashboard { .. }
        | HubCommands::Diff { .. }
        | HubCommands::Daemon { .. }
        | HubCommands::Serve { .. } => {
            unreachable!()
        }
    }

    Ok(())
}
