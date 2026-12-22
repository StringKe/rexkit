use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::Config;
use crate::rex_client::RexClient;

pub const LAUNCH_AGENT_COMPANION_LABEL: &str = "dev.rexkit.companion";
pub const DEFAULT_MAGPIE_MCP_AGENTS: &str = "antigravity,claude,codex,cursor,opencode";

pub(crate) fn magpie_mcp_setup_commands(bin_path: &Path) -> Vec<Vec<String>> {
    let bin_str = bin_path.display().to_string();
    vec![
        vec![
            "library".into(),
            "mcp".into(),
            "add".into(),
            "rexkit".into(),
            bin_str,
            "mcp".into(),
            "--local".into(),
        ],
        vec![
            "library".into(),
            "mcp".into(),
            "agents".into(),
            "rexkit".into(),
            DEFAULT_MAGPIE_MCP_AGENTS.into(),
        ],
        vec!["library".into(), "sync".into()],
    ]
}

const EXAMPLE_CONFIG_TOML: &str = include_str!("../config.example.toml");
const LUA_INIT_SRC: &str = include_str!("../lua/rexkit/init.lua");
const SKILL_MD_SRC: &str = include_str!("../skills/rexkit/SKILL.md");
const LUA_BLOCK_BEGIN: &str = "-- rexkit:begin";
const LUA_BLOCK_END: &str = "-- rexkit:end";

#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    pub apply: bool,
    pub bin: bool,
    pub lua: bool,
    pub register_mcp: bool,
    pub skill: bool,
    /// Optional: generate ~/.config/rexkit/config.toml (off by default; configure in ~/.config/rex/init.lua)
    pub config: bool,
    /// Optional: generate & optionally load macOS LaunchAgent for `rexkit companion` (off by default)
    pub launch_agent: bool,
    pub load_agent: bool,
}

impl InstallOptions {
    pub fn any_action_selected(&self) -> bool {
        self.apply
            || self.bin
            || self.lua
            || self.register_mcp
            || self.skill
            || self.config
            || self.launch_agent
            || self.load_agent
    }

    fn effective_bin(&self) -> bool {
        self.apply || self.bin
    }

    fn effective_lua(&self) -> bool {
        self.apply || self.lua
    }

    fn effective_register_mcp(&self) -> bool {
        self.apply || self.register_mcp
    }

    fn effective_skill(&self) -> bool {
        self.apply || self.skill
    }

    fn effective_config(&self) -> bool {
        self.config
    }

    fn effective_launch_agent(&self) -> bool {
        self.launch_agent || self.load_agent
    }
}

#[derive(Debug, Clone, Default)]
pub struct UninstallOptions {
    pub apply: bool,
    pub remove_config: bool,
    pub remove_data: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallStep {
    pub name: String,
    pub status: String,
    pub path: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub applied: bool,
    pub binary_path: String,
    pub steps: Vec<InstallStep>,
    pub magpie_mcp_command: String,
    pub next_steps: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

fn home_dir() -> Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| anyhow!("unable to determine home directory"))
}

fn local_bin_path(home: &Path) -> PathBuf {
    home.join(".local").join("bin").join("rexkit")
}

fn agent_skill_path(home: &Path) -> PathBuf {
    home.join(".agents")
        .join("skills")
        .join("rexkit")
        .join("SKILL.md")
}

fn rex_config_dir(home: &Path) -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("rex");
    }
    home.join(".config").join("rex")
}

fn launch_agents_dir(home: &Path) -> PathBuf {
    home.join("Library").join("LaunchAgents")
}

fn log_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library").join("Logs").join("rexkit")
    }
    #[cfg(not(target_os = "macos"))]
    {
        Config::data_dir().join("logs")
    }
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn render_launch_agent_plist(
    label: &str,
    bin_path: &Path,
    args: &[&str],
    stdout_log: &Path,
    stderr_log: &Path,
    interactive_gui: bool,
) -> String {
    let mut program_args = String::new();
    program_args.push_str(&format!(
        "        <string>{}</string>\n",
        xml_escape(&bin_path.to_string_lossy())
    ));
    for arg in args {
        program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }
    let session_type = if interactive_gui { "Aqua" } else { "Background" };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{program_args}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>LimitLoadToSessionType</key>
    <string>{session_type}</string>
    <key>StandardOutPath</key>
    <string>{stdout}</string>
    <key>StandardErrorPath</key>
    <string>{stderr}</string>
</dict>
</plist>
"#,
        label = xml_escape(label),
        program_args = program_args,
        session_type = session_type,
        stdout = xml_escape(&stdout_log.to_string_lossy()),
        stderr = xml_escape(&stderr_log.to_string_lossy()),
    )
}

pub fn lua_managed_block() -> String {
    format!(
        "{LUA_BLOCK_BEGIN}\npackage.path = (os.getenv(\"HOME\") or \".\") .. \"/.config/rex/?.lua;\" .. (os.getenv(\"HOME\") or \".\") .. \"/.config/rex/?/init.lua;\" .. package.path\nrequire(\"rexkit\").setup()\n{LUA_BLOCK_END}\n"
    )
}

pub fn upsert_managed_block(existing: &str, block: &str) -> String {
    if let (Some(start), Some(end_rel)) =
        (existing.find(LUA_BLOCK_BEGIN), existing.find(LUA_BLOCK_END))
        && end_rel >= start
    {
        let after_end = end_rel + LUA_BLOCK_END.len();
        let tail_start = if existing[after_end..].starts_with('\n') {
            after_end + 1
        } else {
            after_end
        };
        let mut out = String::with_capacity(existing.len() + block.len());
        out.push_str(&existing[..start]);
        out.push_str(block);
        out.push_str(&existing[tail_start..]);
        return out;
    }

    let mut out = existing.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(block);
    out
}

pub fn remove_managed_block(existing: &str) -> (String, bool) {
    if let (Some(start), Some(end_rel)) =
        (existing.find(LUA_BLOCK_BEGIN), existing.find(LUA_BLOCK_END))
        && end_rel >= start
    {
        let after_end = end_rel + LUA_BLOCK_END.len();
        let tail_start = if existing[after_end..].starts_with('\n') {
            after_end + 1
        } else {
            after_end
        };
        let prefix = existing[..start].trim_end_matches('\n');
        let suffix = existing[tail_start..].trim_start_matches('\n');
        let combined = match (prefix.is_empty(), suffix.is_empty()) {
            (true, true) => String::new(),
            (true, false) => format!("{suffix}\n"),
            (false, true) => format!("{prefix}\n"),
            (false, false) => format!("{prefix}\n\n{suffix}"),
        };
        return (combined, true);
    }
    (existing.to_string(), false)
}

pub fn run_install(opts: &InstallOptions) -> Result<InstallReport> {
    let home = home_dir()?;
    let current_exe =
        std::env::current_exe().context("failed to determine current rexkit executable")?;
    let bin_dest = local_bin_path(&home);
    let cfg_path = Config::config_path();
    let rex_dir = rex_config_dir(&home);
    let lua_module_path = rex_dir.join("rexkit").join("init.lua");
    let rex_init_path = rex_dir.join("init.lua");
    let skill_path = agent_skill_path(&home);
    let agents_dir = launch_agents_dir(&home);
    let logs = log_dir(&home);
    let companion_plist_path = agents_dir.join(format!("{LAUNCH_AGENT_COMPANION_LABEL}.plist"));

    let effective_bin = if opts.effective_bin() || bin_dest.exists() {
        bin_dest.clone()
    } else {
        current_exe.clone()
    };

    let magpie_mcp_command = format!(
        "magpie library mcp add rexkit {} mcp --local",
        effective_bin.display()
    );

    let mut steps = Vec::new();
    let applied = opts.any_action_selected();

    if !applied {
        steps.push(InstallStep {
            name: "binary".into(),
            status: "planned".into(),
            path: Some(bin_dest.display().to_string()),
            detail: format!("将软链 {} -> {}", current_exe.display(), bin_dest.display()),
        });
        steps.push(InstallStep {
            name: "lua_module".into(),
            status: "planned".into(),
            path: Some(lua_module_path.display().to_string()),
            detail: format!(
                "将写入 Rex Lua 模块、幂等接入 {} 并执行 `rex config reload`",
                rex_init_path.display()
            ),
        });
        steps.push(InstallStep {
            name: "magpie_mcp".into(),
            status: "planned".into(),
            path: None,
            detail: format!("将执行 `{magpie_mcp_command}`"),
        });
        steps.push(InstallStep {
            name: "agent_skill".into(),
            status: "planned".into(),
            path: Some(skill_path.display().to_string()),
            detail: "将写入 Agent 技能说明文件".into(),
        });

        return Ok(InstallReport {
            applied: false,
            binary_path: effective_bin.display().to_string(),
            steps,
            magpie_mcp_command,
            next_steps: vec![
                "执行 `rexkit install --apply` 完成标准 4 步接入（二进制、Rex init.lua、Magpie MCP、Skill，不安装后台守护进程）。".into(),
                "可在 Rex 命令面板运行 `RexKit: Toggle Cmd+Click Helper` 按需启停物理 Cmd+Click 伴侣。".into(),
                "如需开机自启伴侣，可显式追加 `--launch-agent --load-agent`；如需独立 TOML 配置，可追加 `--config`。".into(),
            ],
        });
    }

    if opts.effective_bin() {
        if let Some(parent) = bin_dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if current_exe != bin_dest {
            if bin_dest.exists() || bin_dest.symlink_metadata().is_ok() {
                fs::remove_file(&bin_dest)?;
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&current_exe, &bin_dest).with_context(|| {
                    format!(
                        "failed to symlink {} -> {}",
                        current_exe.display(),
                        bin_dest.display()
                    )
                })?;
            }
            #[cfg(not(unix))]
            {
                fs::copy(&current_exe, &bin_dest)?;
            }
            steps.push(InstallStep {
                name: "binary".into(),
                status: "linked".into(),
                path: Some(bin_dest.display().to_string()),
                detail: format!("已软链自 {}", current_exe.display()),
            });
        } else {
            steps.push(InstallStep {
                name: "binary".into(),
                status: "ok".into(),
                path: Some(bin_dest.display().to_string()),
                detail: "当前二进制已在目标路径".into(),
            });
        }
    }

    if opts.effective_lua() {
        if let Some(parent) = lua_module_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&lua_module_path, LUA_INIT_SRC)?;
        let existing_init = if rex_init_path.exists() {
            fs::read_to_string(&rex_init_path)?
        } else {
            String::new()
        };
        let updated_init = upsert_managed_block(&existing_init, &lua_managed_block());
        fs::write(&rex_init_path, updated_init)?;
        steps.push(InstallStep {
            name: "lua_module".into(),
            status: "installed".into(),
            path: Some(lua_module_path.display().to_string()),
            detail: format!("已写入 Lua 模块并幂等接入 {}", rex_init_path.display()),
        });

        let rex = RexClient::new();
        match Command::new(rex.rex_bin())
            .args(["config", "reload"])
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => steps.push(InstallStep {
                name: "rex_config_reload".into(),
                status: "reloaded".into(),
                path: Some(rex_init_path.display().to_string()),
                detail: "rex config reload 成功".into(),
            }),
            Ok(o) => steps.push(InstallStep {
                name: "rex_config_reload".into(),
                status: "warn".into(),
                path: Some(rex_init_path.display().to_string()),
                detail: format!(
                    "rex config reload 返回非零：{}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
            }),
            Err(e) => steps.push(InstallStep {
                name: "rex_config_reload".into(),
                status: "warn".into(),
                path: Some(rex_init_path.display().to_string()),
                detail: format!("无法执行 rex config reload：{e}"),
            }),
        }
    }

    if opts.effective_register_mcp() {
        let magpie_bin = find_tool("magpie").unwrap_or_else(|| PathBuf::from("magpie"));
        let cmds = magpie_mcp_setup_commands(&effective_bin);
        let already_registered = Command::new(&magpie_bin)
            .args(["library", "mcp", "show", "rexkit"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let mut magpie_ok = already_registered;
        if already_registered {
            steps.push(InstallStep {
                name: "magpie_mcp".into(),
                status: "ok".into(),
                path: None,
                detail: "rexkit 已在 Magpie MCP 中注册（幂等保留）".into(),
            });
        } else {
            let out = Command::new(&magpie_bin).args(&cmds[0]).output();
            match out {
                Ok(o) if o.status.success() => {
                    magpie_ok = true;
                    steps.push(InstallStep {
                        name: "magpie_mcp".into(),
                        status: "registered".into(),
                        path: None,
                        detail: {
                            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                            if s.is_empty() {
                                format!("已注册：{magpie_mcp_command}")
                            } else {
                                s
                            }
                        },
                    });
                }
                Ok(o) => steps.push(InstallStep {
                    name: "magpie_mcp".into(),
                    status: "warn".into(),
                    path: None,
                    detail: format!(
                        "magpie 返回非零退出码：{}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ),
                }),
                Err(e) => steps.push(InstallStep {
                    name: "magpie_mcp".into(),
                    status: "warn".into(),
                    path: None,
                    detail: format!("未找到或无法执行 magpie：{e}"),
                }),
            }
        }

        if magpie_ok {
            match Command::new(&magpie_bin).args(&cmds[1]).output() {
                Ok(o) if o.status.success() => steps.push(InstallStep {
                    name: "magpie_mcp_agents".into(),
                    status: "configured".into(),
                    path: None,
                    detail: format!("已授权 Agent：{DEFAULT_MAGPIE_MCP_AGENTS}"),
                }),
                Ok(o) => steps.push(InstallStep {
                    name: "magpie_mcp_agents".into(),
                    status: "warn".into(),
                    path: None,
                    detail: format!(
                        "magpie library mcp agents 返回非零：{}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ),
                }),
                Err(e) => steps.push(InstallStep {
                    name: "magpie_mcp_agents".into(),
                    status: "warn".into(),
                    path: None,
                    detail: format!("无法执行 magpie library mcp agents：{e}"),
                }),
            }

            match Command::new(&magpie_bin).args(&cmds[2]).output() {
                Ok(o) if o.status.success() => steps.push(InstallStep {
                    name: "magpie_library_sync".into(),
                    status: "synced".into(),
                    path: None,
                    detail: "magpie library sync 成功".into(),
                }),
                Ok(o) => steps.push(InstallStep {
                    name: "magpie_library_sync".into(),
                    status: "warn".into(),
                    path: None,
                    detail: format!(
                        "magpie library sync 返回非零：{}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ),
                }),
                Err(e) => steps.push(InstallStep {
                    name: "magpie_library_sync".into(),
                    status: "warn".into(),
                    path: None,
                    detail: format!("无法执行 magpie library sync：{e}"),
                }),
            }
        }
    }

    if opts.effective_skill() {
        if let Some(parent) = skill_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&skill_path, SKILL_MD_SRC)?;
        steps.push(InstallStep {
            name: "agent_skill".into(),
            status: "installed".into(),
            path: Some(skill_path.display().to_string()),
            detail: "已写入 Agent 技能说明".into(),
        });
    }

    if opts.effective_config() {
        if cfg_path.exists() {
            steps.push(InstallStep {
                name: "config".into(),
                status: "skipped".into(),
                path: Some(cfg_path.display().to_string()),
                detail: "配置文件已存在，保留原样".into(),
            });
        } else {
            if let Some(parent) = cfg_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&cfg_path, EXAMPLE_CONFIG_TOML)?;
            steps.push(InstallStep {
                name: "config".into(),
                status: "created".into(),
                path: Some(cfg_path.display().to_string()),
                detail: "已生成可选 TOML 配置文件".into(),
            });
        }
    }

    if opts.effective_launch_agent() {
        fs::create_dir_all(&agents_dir)?;
        fs::create_dir_all(&logs)?;
        let companion_plist = render_launch_agent_plist(
            LAUNCH_AGENT_COMPANION_LABEL,
            &effective_bin,
            &["companion"],
            &logs.join("companion.out.log"),
            &logs.join("companion.err.log"),
            true,
        );
        fs::write(&companion_plist_path, companion_plist)?;
        steps.push(InstallStep {
            name: "launch_agent_companion".into(),
            status: "written".into(),
            path: Some(companion_plist_path.display().to_string()),
            detail: format!("已写入 {}", companion_plist_path.display()),
        });

        if opts.load_agent {
            #[cfg(target_os = "macos")]
            {
                let _ = Command::new("launchctl")
                    .args(["unload", "-w"])
                    .arg(&companion_plist_path)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let status = Command::new("launchctl")
                    .args(["load", "-w"])
                    .arg(&companion_plist_path)
                    .output()?;
                steps.push(InstallStep {
                    name: "load_launch_agent_companion".into(),
                    status: if status.status.success() { "loaded" } else { "warn" }.into(),
                    path: Some(companion_plist_path.display().to_string()),
                    detail: if status.status.success() {
                        "launchctl load 成功".into()
                    } else {
                        String::from_utf8_lossy(&status.stderr).trim().to_string()
                    },
                });
            }
        }
    }

    let mut next_steps = Vec::new();
    next_steps.push("可在 Rex 命令面板运行 `RexKit: Toggle Cmd+Click Helper` 按需启停物理 Cmd+Click 辅助进程。".into());
    next_steps.push("运行 `rexkit doctor --json` 与 `rex keymap` 核验接入状态。".into());

    Ok(InstallReport {
        applied: true,
        binary_path: effective_bin.display().to_string(),
        steps,
        magpie_mcp_command,
        next_steps,
    })
}

pub fn run_uninstall(opts: &UninstallOptions) -> Result<InstallReport> {
    let home = home_dir()?;
    let bin_dest = local_bin_path(&home);
    let cfg_path = Config::config_path();
    let data_dir = Config::data_dir();
    let rex_dir = rex_config_dir(&home);
    let lua_module_path = rex_dir.join("rexkit").join("init.lua");
    let rex_init_path = rex_dir.join("init.lua");
    let skill_path = agent_skill_path(&home);
    let agents_dir = launch_agents_dir(&home);
    let companion_plist_path = agents_dir.join(format!("{LAUNCH_AGENT_COMPANION_LABEL}.plist"));

    let mut steps = Vec::new();

    if !opts.apply {
        for (name, path) in [
            ("launch_agent_companion", &companion_plist_path),
            ("lua_module", &lua_module_path),
            ("rex_init_hook", &rex_init_path),
            ("agent_skill", &skill_path),
            ("binary", &bin_dest),
        ] {
            if path.exists() || path.symlink_metadata().is_ok() {
                steps.push(InstallStep {
                    name: name.into(),
                    status: "planned_remove".into(),
                    path: Some(path.display().to_string()),
                    detail: "加上 `--apply` 后将清理该项".into(),
                });
            }
        }
        if opts.remove_config && cfg_path.exists() {
            steps.push(InstallStep {
                name: "config".into(),
                status: "planned_remove".into(),
                path: Some(cfg_path.display().to_string()),
                detail: "加上 `--apply --remove-config` 后将删除配置文件".into(),
            });
        }
        if opts.remove_data && data_dir.exists() {
            steps.push(InstallStep {
                name: "data_dir".into(),
                status: "planned_remove".into(),
                path: Some(data_dir.display().to_string()),
                detail: "加上 `--apply --remove-data` 后将删除数据目录".into(),
            });
        }
        return Ok(InstallReport {
            applied: false,
            binary_path: bin_dest.display().to_string(),
            steps,
            magpie_mcp_command: "magpie library mcp rm rexkit".into(),
            next_steps: vec!["确认后运行 `rexkit uninstall --apply` 执行卸载。".into()],
        });
    }

    #[cfg(target_os = "macos")]
    if companion_plist_path.exists() {
        let _ = Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(&companion_plist_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        fs::remove_file(&companion_plist_path)?;
        steps.push(InstallStep {
            name: "launch_agent_companion".into(),
            status: "removed".into(),
            path: Some(companion_plist_path.display().to_string()),
            detail: "已卸载并移除可选 LaunchAgent".into(),
        });
    }

    if rex_init_path.exists() {
        let content = fs::read_to_string(&rex_init_path)?;
        let (cleaned, changed) = remove_managed_block(&content);
        if changed {
            fs::write(&rex_init_path, cleaned)?;
            steps.push(InstallStep {
                name: "rex_init_hook".into(),
                status: "cleaned".into(),
                path: Some(rex_init_path.display().to_string()),
                detail: "已从 init.lua 移除 rexkit 受管块，保留其他配置".into(),
            });
        }
    }

    if lua_module_path.exists() {
        fs::remove_file(&lua_module_path)?;
        if let Some(parent) = lua_module_path.parent() {
            let _ = fs::remove_dir(parent);
        }
        steps.push(InstallStep {
            name: "lua_module".into(),
            status: "removed".into(),
            path: Some(lua_module_path.display().to_string()),
            detail: "已移除 Lua 模块".into(),
        });
    }

    if skill_path.exists() {
        fs::remove_file(&skill_path)?;
        if let Some(parent) = skill_path.parent() {
            let _ = fs::remove_dir(parent);
        }
        steps.push(InstallStep {
            name: "agent_skill".into(),
            status: "removed".into(),
            path: Some(skill_path.display().to_string()),
            detail: "已移除 Agent 技能文件".into(),
        });
    }

    if bin_dest.exists() || bin_dest.symlink_metadata().is_ok() {
        fs::remove_file(&bin_dest)?;
        steps.push(InstallStep {
            name: "binary".into(),
            status: "removed".into(),
            path: Some(bin_dest.display().to_string()),
            detail: "已移除本地可执行链接".into(),
        });
    }

    if opts.remove_config && cfg_path.exists() {
        fs::remove_file(&cfg_path)?;
        steps.push(InstallStep {
            name: "config".into(),
            status: "removed".into(),
            path: Some(cfg_path.display().to_string()),
            detail: "已移除配置文件".into(),
        });
    }

    if opts.remove_data && data_dir.exists() {
        fs::remove_dir_all(&data_dir)?;
        steps.push(InstallStep {
            name: "data_dir".into(),
            status: "removed".into(),
            path: Some(data_dir.display().to_string()),
            detail: "已移除数据目录".into(),
        });
    }

    Ok(InstallReport {
        applied: true,
        binary_path: bin_dest.display().to_string(),
        steps,
        magpie_mcp_command: "magpie library mcp rm rexkit".into(),
        next_steps: vec![
            "如曾注册 Magpie MCP，可按需执行 `magpie library mcp rm rexkit`。".into(),
            "运行 `rex config reload` 刷新 Rex 配置。".into(),
        ],
    })
}

fn find_tool(bin: &str) -> Option<PathBuf> {
    find_tool_with(
        bin,
        std::env::var_os("PATH").as_deref(),
        dirs::home_dir().as_deref(),
    )
}

fn find_tool_with(
    bin: &str,
    path_var: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(pv) = path_var {
        for dir in std::env::split_paths(pv) {
            let cand = dir.join(bin);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    let mut extra_dirs: Vec<PathBuf> = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(h) = home {
        extra_dirs.push(h.join(".local").join("bin"));
        extra_dirs.push(h.join(".bun").join("bin"));
        extra_dirs.push(h.join(".npm-global").join("bin"));
        extra_dirs.push(h.join(".cargo").join("bin"));
    }
    for dir in extra_dirs {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }

    let mut app_candidates: Vec<PathBuf> = Vec::new();
    match bin {
        "cursor" => {
            app_candidates.push(PathBuf::from(
                "/Applications/Cursor.app/Contents/Resources/app/bin/cursor",
            ));
            if let Some(h) = home {
                app_candidates.push(
                    h.join("Applications")
                        .join("Cursor.app")
                        .join("Contents/Resources/app/bin/cursor"),
                );
            }
        }
        "code" => {
            app_candidates.push(PathBuf::from(
                "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
            ));
            if let Some(h) = home {
                app_candidates.push(
                    h.join("Applications")
                        .join("Visual Studio Code.app")
                        .join("Contents/Resources/app/bin/code"),
                );
            }
        }
        "zed" => {
            app_candidates.push(PathBuf::from("/Applications/Zed.app/Contents/MacOS/cli"));
            if let Some(h) = home {
                app_candidates.push(
                    h.join("Applications")
                        .join("Zed.app")
                        .join("Contents/MacOS/cli"),
                );
            }
        }
        _ => {}
    }
    for cand in app_candidates {
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn evaluate_rex_ax_probe(ax_val: &Value) -> (&'static str, String, Option<String>) {
    let trusted = ax_val
        .get("accessibility_trusted")
        .or_else(|| ax_val.get("trusted"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let rex_found = ax_val.get("rex_pid").and_then(|v| v.as_i64()).is_some();
    let ax_ok = ax_val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let range_ok = ax_val
        .get("range_for_position_ok")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let bounds_ok = ax_val
        .get("bounds_for_range_ok")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let probe_ready = ax_ok && range_ok && bounds_ok;

    let status = if trusted && rex_found && probe_ready {
        "ok"
    } else {
        "warn"
    };
    let hint = if !trusted {
        Some("请在「系统设置 -> 隐私与安全性 -> 辅助功能」授权当前终端或 rexkit 二进制。".into())
    } else if !rex_found {
        Some("未检测到运行中的 Rex.app，启动 Rex 后可进一步验证 AXTextArea 探测。".into())
    } else if !probe_ready {
        Some("已获辅助功能权限且 Rex 在运行，但未在当前桌面探测到可见 AXTextArea（可能位于其他 Space 或最小化）；请将 Rex 窗口切到当前桌面后重试。".into())
    } else {
        None
    };
    let detail = format!(
        "trusted={trusted}, rex_running={rex_found}, ax_ok={ax_ok}, range_for_position={range_ok}, bounds_for_range={bounds_ok}"
    );
    (status, detail, hint)
}

pub fn run_doctor() -> Result<DoctorReport> {
    let mut checks = Vec::new();
    let home = home_dir().unwrap_or_else(|_| PathBuf::from("."));

    // 1. Rex CLI connectivity & API revision
    let rex = RexClient::new();
    match rex.whoami() {
        Ok(w) => {
            let sessions_count = rex.list_sessions().map(|s| s.len()).ok();
            checks.push(DoctorCheck {
                name: "rex_cli".into(),
                status: "ok".into(),
                detail: format!(
                    "rex 可用 (version={}, api_revision={}, sessions={})",
                    w.rex_version.as_deref().unwrap_or("unknown"),
                    w.api_revision
                        .map(|r| r.to_string())
                        .unwrap_or_else(|| "unknown".into()),
                    sessions_count
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".into())
                ),
                hint: None,
                data: Some(json!({
                    "rex_bin": rex.rex_bin(),
                    "whoami": w,
                    "sessions_count": sessions_count,
                })),
            });
        }
        Err(e) => checks.push(DoctorCheck {
            name: "rex_cli".into(),
            status: "error".into(),
            detail: format!("无法连接 rex CLI：{e}"),
            hint: Some("确认 `rex` 在 PATH 中且 Rex Server 正在运行。".into()),
            data: None,
        }),
    }

    // 2. macOS Accessibility & Rex AX probe + companion status
    match crate::companion::probe_rex_ax() {
        Ok(mut ax_val) => {
            let (status, mut detail, hint) = evaluate_rex_ax_probe(&ax_val);
            if let Ok(comp_st) = crate::companion::companion_status() {
                detail.push_str(&format!(
                    ", companion_running={}, companion_pid={}",
                    comp_st.running,
                    comp_st
                        .pid
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "-".into())
                ));
                if let Some(obj) = ax_val.as_object_mut() {
                    obj.insert(
                        "companion".into(),
                        serde_json::to_value(&comp_st).unwrap_or(Value::Null),
                    );
                }
            }
            checks.push(DoctorCheck {
                name: "accessibility_rex_ax".into(),
                status: status.into(),
                detail,
                hint,
                data: Some(ax_val),
            });
        }
        Err(e) => checks.push(DoctorCheck {
            name: "accessibility_rex_ax".into(),
            status: "warn".into(),
            detail: format!("AX 探测失败：{e}"),
            hint: Some("仅 macOS 支持原生 Cmd+Click 悬停伴侣。".into()),
            data: None,
        }),
    }

    // 3. Config, SQLite & Preview socket paths
    let cfg_path = Config::config_path();
    let cfg_result = Config::load();
    let data_dir = Config::data_dir();
    let db_path = Config::hub_db_path();
    let sock_path = Config::preview_socket_path();
    let local_bin = local_bin_path(&home);
    checks.push(DoctorCheck {
        name: "config_and_storage".into(),
        status: if cfg_result.is_ok() { "ok" } else { "error" }.into(),
        detail: match &cfg_result {
            Ok(cfg) => format!(
                "配置加载正常 (mode={:?}, toml_exists={}), hub_db={}, local_bin={}",
                cfg.preview.mode,
                cfg_path.exists(),
                db_path.display(),
                local_bin.exists()
            ),
            Err(e) => format!("配置解析失败：{e}"),
        },
        hint: None,
        data: Some(json!({
            "config_path": cfg_path,
            "config_exists": cfg_path.exists(),
            "data_dir": data_dir,
            "hub_db_path": db_path,
            "hub_db_exists": db_path.exists(),
            "preview_socket_path": sock_path,
            "preview_socket_exists": sock_path.exists(),
            "local_bin_path": local_bin,
            "local_bin_exists": local_bin.exists(),
        })),
    });

    // 4. Editors, Finder / open & utilities
    let tools = [
        ("cursor", find_tool("cursor")),
        ("code", find_tool("code")),
        ("zed", find_tool("zed")),
        ("mmdc", find_tool("mmdc")),
        ("open", find_tool("open")),
        ("lsof", find_tool("lsof")),
        ("git", find_tool("git")),
    ];
    let has_open = tools.iter().any(|(n, p)| *n == "open" && p.is_some());
    let has_editor = tools
        .iter()
        .any(|(n, p)| matches!(*n, "cursor" | "code" | "zed") && p.is_some());
    let tools_map: serde_json::Map<String, Value> = tools
        .iter()
        .map(|(n, p)| {
            (
                (*n).to_string(),
                p.as_ref()
                    .map(|pb| Value::String(pb.display().to_string()))
                    .unwrap_or(Value::Null),
            )
        })
        .collect();
    checks.push(DoctorCheck {
        name: "editors_and_tools".into(),
        status: if has_open && has_editor { "ok" } else { "warn" }.into(),
        detail: format!("open={}, editor_cli={}", has_open, has_editor),
        hint: if !has_editor {
            Some("未在 PATH 中检测到 cursor/code/zed CLI，打开代码文件将回退到系统默认程序。".into())
        } else {
            None
        },
        data: Some(Value::Object(tools_map)),
    });

    // 5. Preview embedded assets
    let sample_html = crate::preview::render_standalone_html("# doctor", false);
    let assets_info = crate::preview::assets_health();
    let preview_ok = !sample_html.is_empty();
    checks.push(DoctorCheck {
        name: "preview_assets".into(),
        status: if preview_ok { "ok" } else { "error" }.into(),
        detail: format!(
            "离线预览模板与嵌入资产就绪 (html_bytes={})",
            sample_html.len()
        ),
        hint: None,
        data: Some(json!({
            "embedded": preview_ok,
            "standalone_html_bytes": sample_html.len(),
            "assets": assets_info,
        })),
    });

    // 6. AI engine log directories (Claude / Antigravity / Codex)
    let claude_dir = home.join(".claude").join("projects");
    let agy_conv_dir = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("conversations");
    let agy_brain_dir = home.join(".gemini").join("antigravity-cli").join("brain");
    let codex_dir = home.join(".codex").join("sessions");
    let existing_engines = [
        claude_dir.exists(),
        agy_conv_dir.exists() || agy_brain_dir.exists(),
        codex_dir.exists(),
    ]
    .into_iter()
    .filter(|b| *b)
    .count();
    checks.push(DoctorCheck {
        name: "engine_log_dirs".into(),
        status: if existing_engines > 0 { "ok" } else { "warn" }.into(),
        detail: format!(
            "claude={}, agy={}, codex={}",
            claude_dir.exists(),
            agy_conv_dir.exists() && agy_brain_dir.exists(),
            codex_dir.exists()
        ),
        hint: None,
        data: Some(json!({
            "claude_projects": { "path": claude_dir, "exists": claude_dir.exists() },
            "agy_conversations": { "path": agy_conv_dir, "exists": agy_conv_dir.exists() },
            "agy_brain": { "path": agy_brain_dir, "exists": agy_brain_dir.exists() },
            "codex_sessions": { "path": codex_dir, "exists": codex_dir.exists() },
        })),
    });

    // 7. Rex init.lua integration & Agent skill
    let rex_dir = rex_config_dir(&home);
    let lua_mod = rex_dir.join("rexkit").join("init.lua");
    let rex_init = rex_dir.join("init.lua");
    let skill_file = agent_skill_path(&home);
    let init_has_hook = rex_init
        .exists()
        .then(|| fs::read_to_string(&rex_init).ok())
        .flatten()
        .map(|s| s.contains("require(\"rexkit\")") || s.contains("require('rexkit')"))
        .unwrap_or(false);
    checks.push(DoctorCheck {
        name: "rex_lua_and_skill".into(),
        status: if lua_mod.exists() && init_has_hook && skill_file.exists() {
            "ok"
        } else {
            "warn"
        }
        .into(),
        detail: format!(
            "lua_module={}, init_hook={}, agent_skill={}",
            lua_mod.exists(),
            init_has_hook,
            skill_file.exists()
        ),
        hint: if !lua_mod.exists() || !init_has_hook || !skill_file.exists() {
            Some("运行 `rexkit install --apply` 完成标准 Rex init.lua 与 Skill 接入。".into())
        } else {
            None
        },
        data: Some(json!({
            "lua_module": lua_mod,
            "lua_module_exists": lua_mod.exists(),
            "rex_init": rex_init,
            "init_has_hook": init_has_hook,
            "agent_skill": skill_file,
            "agent_skill_exists": skill_file.exists(),
        })),
    });

    // 8. Magpie MCP registration status
    let magpie_bin = find_tool("magpie").unwrap_or_else(|| PathBuf::from("magpie"));
    let magpie_check = match Command::new(&magpie_bin)
        .args(["library", "mcp", "show", "rexkit"])
        .stdin(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => DoctorCheck {
            name: "magpie_mcp".into(),
            status: "ok".into(),
            detail: "rexkit 已注册到 Magpie MCP".into(),
            hint: None,
            data: Some(json!({ "magpie_available": true, "registered": true })),
        },
        Ok(_) => DoctorCheck {
            name: "magpie_mcp".into(),
            status: "warn".into(),
            detail: "magpie 可用，但尚未注册 rexkit MCP".into(),
            hint: Some(
                "运行 `rexkit install --apply` 或 `magpie library mcp add rexkit ~/.local/bin/rexkit mcp --local`。"
                    .into(),
            ),
            data: Some(json!({ "magpie_available": true, "registered": false })),
        },
        Err(_) => DoctorCheck {
            name: "magpie_mcp".into(),
            status: "warn".into(),
            detail: "未在 PATH 中检测到 magpie CLI".into(),
            hint: Some("可将 `rexkit mcp` 手动接入任意支持 stdio 的 MCP 客户端。".into()),
            data: Some(json!({ "magpie_available": false, "registered": false })),
        },
    };
    checks.push(magpie_check);

    let ok = checks.iter().all(|c| c.status != "error");
    Ok(DoctorReport { ok, checks })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_block_upsert_and_remove_preserves_user_content() {
        let user_lua = "-- user config\nrex.bind(\"cmd+t\", \"tab.new\")\n";
        let block = lua_managed_block();
        let once = upsert_managed_block(user_lua, &block);
        assert!(once.contains("rex.bind(\"cmd+t\", \"tab.new\")"));
        assert!(once.contains(LUA_BLOCK_BEGIN));
        assert!(once.contains(LUA_BLOCK_END));

        let twice = upsert_managed_block(&once, &block);
        assert_eq!(once, twice, "upsert must be idempotent");

        let (removed, changed) = remove_managed_block(&twice);
        assert!(changed);
        assert!(!removed.contains(LUA_BLOCK_BEGIN));
        assert_eq!(removed.trim(), user_lua.trim());
    }

    #[test]
    fn default_apply_does_not_enable_launch_agent_or_toml_config() {
        let opts = InstallOptions {
            apply: true,
            ..Default::default()
        };
        assert!(opts.effective_bin());
        assert!(opts.effective_lua());
        assert!(opts.effective_register_mcp());
        assert!(opts.effective_skill());
        assert!(!opts.effective_config());
        assert!(!opts.effective_launch_agent());
    }

    #[test]
    fn launch_agent_plist_uses_generic_labels_and_escapes_xml() {
        let plist = render_launch_agent_plist(
            LAUNCH_AGENT_COMPANION_LABEL,
            Path::new("/usr/local/bin/rexkit"),
            &["companion"],
            Path::new("/tmp/a&b.out.log"),
            Path::new("/tmp/a<b.err.log"),
            true,
        );
        assert!(plist.contains("<string>dev.rexkit.companion</string>"));
        assert!(plist.contains("/tmp/a&amp;b.out.log"));
        assert!(plist.contains("/tmp/a&lt;b.err.log"));
        assert!(plist.contains("<string>Aqua</string>"));
    }

    #[test]
    fn ax_probe_evaluation_warns_when_window_offscreen_or_probe_incomplete() {
        let offscreen = json!({
            "accessibility_trusted": true,
            "rex_pid": 1234,
            "ok": false,
            "range_for_position_ok": false,
            "bounds_for_range_ok": false
        });
        let (status, detail, hint) = evaluate_rex_ax_probe(&offscreen);
        assert_eq!(status, "warn");
        assert!(detail.contains("ax_ok=false"));
        assert!(hint.is_some());

        let ready = json!({
            "accessibility_trusted": true,
            "rex_pid": 1234,
            "ok": true,
            "range_for_position_ok": true,
            "bounds_for_range_ok": true
        });
        let (status2, detail2, hint2) = evaluate_rex_ax_probe(&ready);
        assert_eq!(status2, "ok");
        assert!(detail2.contains("bounds_for_range=true"));
        assert!(hint2.is_none());
    }

    #[test]
    fn find_tool_locates_binaries_in_home_extra_dirs_under_minimal_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bun_mmdc = tmp.path().join(".bun").join("bin").join("mmdc");
        fs::create_dir_all(bun_mmdc.parent().unwrap()).unwrap();
        fs::write(&bun_mmdc, "#!/bin/sh\n").unwrap();

        let found = find_tool_with(
            "mmdc",
            Some(std::ffi::OsStr::new("/usr/bin:/bin")),
            Some(tmp.path()),
        );
        assert_eq!(found, Some(bun_mmdc));
    }

    #[test]
    fn magpie_mcp_setup_commands_include_add_agents_and_sync() {
        let cmds = magpie_mcp_setup_commands(Path::new("/usr/local/bin/rexkit"));
        assert_eq!(cmds.len(), 3);
        assert_eq!(
            cmds[0],
            vec![
                "library",
                "mcp",
                "add",
                "rexkit",
                "/usr/local/bin/rexkit",
                "mcp",
                "--local"
            ]
        );
        assert_eq!(
            cmds[1],
            vec![
                "library",
                "mcp",
                "agents",
                "rexkit",
                "antigravity,claude,codex,cursor,opencode"
            ]
        );
        assert_eq!(cmds[2], vec!["library", "sync"]);
    }
}
