use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;
use std::io::{self, Read};
use std::path::PathBuf;

use rexkit::config::{Config, PreviewMode};
use rexkit::hub::{
    CloseRequest, DispatchRequest, FocusRequest, GroupRequest, HubService, InspectDepth,
    InspectRequest, InterventionsRequest, ListFilter, PatrolRequest, RegroupRequest,
    RestartRequest, SendRequest, SortTabsRequest, SpawnRequest, UngroupRequest, WaitEventsRequest,
};
use rexkit::install::{InstallOptions, UninstallOptions};
use rexkit::opener::{HitTarget, ResolveContext};
use rexkit::preview::{PreviewOpenOptions, PreviewRequest};
use rexkit::rex_client::RexClient;

#[derive(Debug, Parser)]
#[command(
    name = "rexkit",
    version,
    about = "Rex 终端伴侣：智能路径打开、原生 Markdown/Mermaid 预览与跨引擎对话总控"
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
    /// 原生窗口预览 Markdown 或 Mermaid 图表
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
    /// 跨引擎 AI 对话发现、巡视、派活与排版编排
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
        /// 可选：生成 dev.rexkit.companion.plist（默认关闭，推荐用 Rex 命令面板启停）
        #[arg(long)]
        launch_agent: bool,
        /// 可选：配合 --launch-agent 立即加载 LaunchAgent
        #[arg(long)]
        load_agent: bool,
        #[arg(long)]
        json: bool,
    },
    /// 卸载本地安装的链接、Lua 钩子与 LaunchAgent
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
    /// 在 Rex 窗格内嵌运行 Hub 实时态势看板 TUI
    Hub {
        #[arg(long, short = 's')]
        session: Option<String>,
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
enum HubCommands {
    /// 列出全部活跃对话状态表
    Ls {
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long)]
        engine: Option<String>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        exclude_shell: bool,
        #[arg(long)]
        json: bool,
    },
    /// 按需深度检查指定对话
    Inspect {
        target: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long, value_enum, default_value_t = CliInspectDepth::Summary)]
        depth: CliInspectDepth,
        #[arg(long)]
        turns: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// 一键全局巡视异常、空闲与用户插话
    Patrol {
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long, default_value = "default")]
        consumer: String,
        #[arg(long)]
        advance: bool,
        #[arg(long)]
        json: bool,
    },
    /// 按游标拉取全引擎用户真实插话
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
    /// 原子发送消息（含确认框保护与投递回执）
    Tell {
        target: String,
        message: String,
        #[arg(long, short = 's')]
        session: Option<String>,
        #[arg(long, default_value_t = 0)]
        wait_approval: u64,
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
        #[arg(long)]
        swarm: bool,
        #[arg(long)]
        reply_file: Option<PathBuf>,
        #[arg(long, default_value_t = 0)]
        wait_approval: u64,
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
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        task_file: Option<PathBuf>,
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
        #[arg(long)]
        json: bool,
    },
    /// 打开实时对话态势看板（默认 Rex 内嵌分屏，支持 --mode split|float|window）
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
    /// 运行 Hub 后台事件同步守护进程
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
                None => {
                    return Err(anyhow!("未识别到有效路径：{target}"));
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
                    println!("opened markdown preview (tab={}, mode={})", res.tab_id, res.mode);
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
                        println!("opened mermaid preview (tab={}, mode={})", res.tab_id, res.mode);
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
                        println!("opened mermaid preview (tab={}, mode={})", res.tab_id, res.mode);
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
            EmbedViewCommands::Hub { session } => {
                rexkit::preview::run_embed_hub(session, cfg)?;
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
                println!("opened hub dashboard (tab={}, mode={})", res.tab_id, res.mode);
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
        _ => {}
    }

    let svc = HubService::new(cfg)?;
    match action {
        HubCommands::Ls {
            session,
            engine,
            state,
            exclude_shell,
            json: as_json,
        } => {
            let resp = svc.list(ListFilter {
                session,
                engine,
                state,
                include_shell: !exclude_shell,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                println!("{:<28} {:<10} {:<18} {}", "LABEL", "ENGINE", "STATE", "CWD");
                for c in &resp.conversations {
                    println!(
                        "{:<28} {:<10} {:<18} {}",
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
            depth,
            turns,
            json: as_json,
        } => {
            let resp = svc.inspect(InspectRequest {
                target,
                session,
                depth: depth.into(),
                turns,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Patrol {
            session,
            consumer,
            advance,
            json: as_json,
        } => {
            let resp = svc.patrol(PatrolRequest {
                session,
                consumer,
                advance_cursor: advance,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Interventions {
            consumer,
            session,
            since,
            limit,
            advance,
            json: as_json,
        } => {
            let resp = svc.user_interventions(InterventionsRequest {
                consumer,
                session,
                since,
                limit,
                advance_cursor: advance,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Tell {
            target,
            message,
            session,
            wait_approval,
            force,
            timeout,
            json: as_json,
        } => {
            let resp = svc.send(SendRequest {
                target,
                message,
                session,
                wait_approval_secs: wait_approval,
                force,
                timeout_secs: timeout,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Dispatch {
            target,
            task_file,
            task,
            from,
            session,
            swarm,
            reply_file,
            wait_approval,
            json: as_json,
        } => {
            let resp = svc.dispatch(DispatchRequest {
                target,
                task_file,
                task,
                from_label: from,
                session,
                swarm,
                reply_file,
                wait_approval_secs: wait_approval,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Spawn {
            label,
            cwd,
            engine,
            session,
            prompt,
            task_file,
            focus,
            json: as_json,
        } => {
            let resp = svc.spawn(SpawnRequest {
                label,
                cwd,
                engine,
                session,
                prompt,
                task_file,
                focus,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Restart {
            target,
            session,
            engine,
            cwd,
            prompt,
            task_file,
            json: as_json,
        } => {
            let resp = svc.restart(RestartRequest {
                target,
                session,
                engine,
                cwd,
                prompt,
                task_file,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Close {
            target,
            session,
            force,
            json: as_json,
        } => {
            let resp = svc.close(CloseRequest {
                target,
                session,
                force,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Group {
            targets,
            label,
            session,
            json: as_json,
        } => {
            let resp = svc.group(GroupRequest {
                targets,
                label,
                session,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Ungroup {
            target,
            session,
            json: as_json,
        } => {
            let resp = svc.ungroup(UngroupRequest { target, session })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Regroup {
            targets,
            label,
            session,
            json: as_json,
        } => {
            let resp = svc.regroup(RegroupRequest {
                targets,
                label,
                session,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Sort {
            order,
            session,
            json: as_json,
        } => {
            let resp = svc.sort_tabs(SortTabsRequest { order, session })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Wait {
            targets,
            states,
            interventions,
            consumer,
            timeout,
            json: as_json,
        } => {
            let resp = svc.wait_events(WaitEventsRequest {
                targets,
                states,
                include_interventions: interventions,
                consumer,
                timeout_secs: timeout,
            })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Focus {
            target,
            session,
            json: as_json,
        } => {
            let resp = svc.focus(FocusRequest { target, session })?;
            if as_json {
                print_json(&resp)?;
            } else {
                print_json(&resp)?;
            }
        }
        HubCommands::Dashboard { .. } | HubCommands::Daemon { .. } => unreachable!(),
    }

    Ok(())
}
