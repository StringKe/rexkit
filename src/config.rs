use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub opener: OpenerConfig,
    pub companion: CompanionConfig,
    pub preview: PreviewConfig,
    pub remote: RemoteConfig,
    pub hub: HubConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenerConfig {
    pub default_action: DefaultAction,
    pub folder_action: FolderAction,
    pub folder_alt_action: FolderAction,
    pub editor: EditorKind,
    pub markdown_action: MarkdownAction,
    pub editor_bin: Option<String>,
    pub editor_app: Option<String>,
    pub editor_args: Option<Vec<String>>,
    pub editor_dir_args: Option<Vec<String>>,
    pub editor_reuse_window: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    pub enabled: bool,
    pub cache_dir: Option<String>,
    /// Map of SSH host alias -> remote path prefixes (e.g. `"{ devbox-nl = ["/data"] }"`).
    /// Used as a fallback when the current Rex pane is not in an automatically detected SSH session.
    pub remote_hosts: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultAction {
    Smart,
    Editor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderAction {
    Finder,
    Editor,
    Cursor,
    Code,
    Zed,
    RexTab,
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorKind {
    Cursor,
    Code,
    Zed,
    Windsurf,
    Antigravity,
    Subl,
    Open,
    Custom(String),
}

impl EditorKind {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "cursor" => Self::Cursor,
            "code" | "vscode" | "vs_code" => Self::Code,
            "zed" => Self::Zed,
            "windsurf" => Self::Windsurf,
            "antigravity" | "agy" => Self::Antigravity,
            "subl" | "sublime" | "sublime_text" => Self::Subl,
            "open" => Self::Open,
            _ => Self::Custom(trimmed.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Cursor => "cursor",
            Self::Code => "code",
            Self::Zed => "zed",
            Self::Windsurf => "windsurf",
            Self::Antigravity => "antigravity",
            Self::Subl => "subl",
            Self::Open => "open",
            Self::Custom(name) => name.as_str(),
        }
    }
}

impl Serialize for EditorKind {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EditorKind {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::Cursor);
        }
        Ok(Self::parse(trimmed))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkdownAction {
    Preview,
    Editor,
    Open,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CompanionConfig {
    pub hover_highlight: bool,
    pub hover_throttle_ms: u64,
    pub intercept_mermaid: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewMode {
    Split,
    Float,
    Window,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PreviewConfig {
    pub mode: PreviewMode,
    pub split_ratio: f64,
    pub float_bounds: [f64; 4],
    pub always_on_top: bool,
    pub width: u32,
    pub height: u32,
    pub watch_files: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalConfig {
    pub allow_coordinator_approve: bool,
    pub auto_approve_safe: bool,
    pub extra_allow_commands: Vec<String>,
    pub extra_deny_patterns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HubConfig {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub skip_permission_prompts: bool,
    pub poll_interval_secs: u64,
    pub summary_user_turns: usize,
    pub deliver_timeout_secs: u64,
    pub approval: ApprovalConfig,
    /// Optional per-host capability tags (e.g. `devbox-nl = ["linux-96c", "docker"]`).
    #[serde(default)]
    pub host_capabilities: HashMap<String, Vec<String>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            opener: OpenerConfig::default(),
            companion: CompanionConfig::default(),
            preview: PreviewConfig::default(),
            remote: RemoteConfig::default(),
            hub: HubConfig::default(),
        }
    }
}

impl Default for OpenerConfig {
    fn default() -> Self {
        Self {
            default_action: DefaultAction::Smart,
            folder_action: FolderAction::Finder,
            folder_alt_action: FolderAction::RexTab,
            editor: EditorKind::Cursor,
            markdown_action: MarkdownAction::Preview,
            editor_bin: None,
            editor_app: None,
            editor_args: None,
            editor_dir_args: None,
            editor_reuse_window: true,
        }
    }
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cache_dir: None,
            remote_hosts: HashMap::new(),
        }
    }
}

impl Default for CompanionConfig {
    fn default() -> Self {
        Self {
            hover_highlight: true,
            hover_throttle_ms: 30,
            intercept_mermaid: true,
        }
    }
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            mode: PreviewMode::Split,
            split_ratio: 0.55,
            float_bounds: [0.10, 0.08, 0.80, 0.84],
            always_on_top: false,
            width: 1100,
            height: 780,
            watch_files: true,
        }
    }
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            skip_permission_prompts: false,
            poll_interval_secs: 15,
            summary_user_turns: 5,
            deliver_timeout_secs: 20,
            approval: ApprovalConfig::default(),
            host_capabilities: HashMap::new(),
        }
    }
}

impl Config {
    pub fn config_path() -> PathBuf {
        if let Ok(p) = std::env::var("REXKIT_CONFIG") {
            return PathBuf::from(p);
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config")
            .join("rexkit")
            .join("config.toml")
    }

    pub fn data_dir() -> PathBuf {
        if let Ok(p) = std::env::var("REXKIT_DATA_DIR") {
            return PathBuf::from(p);
        }
        #[cfg(target_os = "macos")]
        {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("Library")
                .join("Application Support")
                .join("rexkit")
        }
        #[cfg(not(target_os = "macos"))]
        {
            dirs::data_local_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("rexkit")
        }
    }

    pub fn preview_socket_path() -> PathBuf {
        Self::data_dir().join("preview.sock")
    }

    pub fn embed_cache_dir() -> PathBuf {
        Self::data_dir().join("embed-cache")
    }

    pub fn hub_db_path() -> PathBuf {
        Self::data_dir().join("hub.db")
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        let mut cfg = Self::load_from(&path)?;
        cfg.apply_env_overrides();
        Ok(cfg)
    }

    pub fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("REXKIT_PREVIEW_MODE") {
            match v.trim().to_ascii_lowercase().as_str() {
                "split" => self.preview.mode = PreviewMode::Split,
                "float" => self.preview.mode = PreviewMode::Float,
                "window" => self.preview.mode = PreviewMode::Window,
                _ => {}
            }
        }
        if let Ok(v) = std::env::var("REXKIT_OPENER_DEFAULT_ACTION") {
            match v.trim().to_ascii_lowercase().as_str() {
                "smart" => self.opener.default_action = DefaultAction::Smart,
                "editor" => self.opener.default_action = DefaultAction::Editor,
                _ => {}
            }
        }
        if let Ok(v) = std::env::var("REXKIT_OPENER_FOLDER")
            && let Some(action) = parse_folder_action(&v)
        {
            self.opener.folder_action = action;
        }
        if let Ok(v) = std::env::var("REXKIT_OPENER_FOLDER_ALT")
            && let Some(action) = parse_folder_action(&v)
        {
            self.opener.folder_alt_action = action;
        }
        if let Ok(v) = std::env::var("REXKIT_OPENER_EDITOR") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.opener.editor = EditorKind::parse(trimmed);
            }
        }
        if let Ok(v) = std::env::var("REXKIT_OPENER_EDITOR_BIN") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.opener.editor_bin = Some(trimmed.to_string());
            }
        }
        if let Ok(v) = std::env::var("REXKIT_OPENER_EDITOR_APP") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.opener.editor_app = Some(trimmed.to_string());
            }
        }
        if let Ok(v) = std::env::var("REXKIT_OPENER_EDITOR_REUSE_WINDOW")
            && let Some(b) = parse_env_bool(&v)
        {
            self.opener.editor_reuse_window = b;
        }
        if let Ok(v) = std::env::var("REXKIT_OPENER_MARKDOWN") {
            match v.trim().to_ascii_lowercase().as_str() {
                "preview" => self.opener.markdown_action = MarkdownAction::Preview,
                "editor" => self.opener.markdown_action = MarkdownAction::Editor,
                "open" => self.opener.markdown_action = MarkdownAction::Open,
                _ => {}
            }
        }
        if let Ok(v) = std::env::var("REXKIT_ALLOW_COORDINATOR_APPROVE")
            && let Some(b) = parse_env_bool(&v)
        {
            self.hub.approval.allow_coordinator_approve = b;
        }
        if let Ok(v) = std::env::var("REXKIT_AUTO_APPROVE_SAFE")
            && let Some(b) = parse_env_bool(&v)
        {
            self.hub.approval.auto_approve_safe = b;
        }
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config: {}", path.display()))?;
        let cfg: Config = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config: {}", path.display()))?;
        Ok(cfg)
    }
}

fn parse_folder_action(raw: &str) -> Option<FolderAction> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "finder" => Some(FolderAction::Finder),
        "editor" => Some(FolderAction::Editor),
        "cursor" => Some(FolderAction::Cursor),
        "code" => Some(FolderAction::Code),
        "zed" => Some(FolderAction::Zed),
        "rex_tab" => Some(FolderAction::RexTab),
        "open" => Some(FolderAction::Open),
        _ => None,
    }
}

fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_preview_mode_is_split() {
        let cfg = Config::default();
        assert_eq!(cfg.preview.mode, PreviewMode::Split);
        assert!((cfg.preview.split_ratio - 0.55).abs() < f64::EPSILON);
        assert_eq!(cfg.preview.float_bounds, [0.10, 0.08, 0.80, 0.84]);
        assert!(!cfg.hub.approval.allow_coordinator_approve);
        assert!(!cfg.hub.approval.auto_approve_safe);
        assert!(cfg.hub.approval.extra_allow_commands.is_empty());
        assert!(cfg.hub.approval.extra_deny_patterns.is_empty());
    }

    #[test]
    fn parse_env_bool_handles_truthy_and_falsy() {
        assert_eq!(parse_env_bool("true"), Some(true));
        assert_eq!(parse_env_bool("1"), Some(true));
        assert_eq!(parse_env_bool("YES"), Some(true));
        assert_eq!(parse_env_bool("false"), Some(false));
        assert_eq!(parse_env_bool("0"), Some(false));
        assert_eq!(parse_env_bool("off"), Some(false));
        assert_eq!(parse_env_bool("maybe"), None);
    }

    #[test]
    fn opener_default_action_and_custom_editor_parse_from_toml() {
        let raw = r#"
[opener]
default_action = "editor"
folder_action = "editor"
folder_alt_action = "zed"
editor = "WebStorm"
editor_bin = "/usr/local/bin/webstorm"
editor_app = "WebStorm"
editor_args = ["--line", "{line}", "--column", "{col}", "{path}"]
editor_dir_args = ["{path}"]
"#;
        let cfg: Config = toml::from_str(raw).expect("parse opener config");
        assert_eq!(cfg.opener.default_action, DefaultAction::Editor);
        assert_eq!(cfg.opener.folder_action, FolderAction::Editor);
        assert_eq!(cfg.opener.folder_alt_action, FolderAction::Zed);
        assert_eq!(cfg.opener.editor, EditorKind::Custom("WebStorm".into()));
        assert_eq!(
            cfg.opener.editor_bin.as_deref(),
            Some("/usr/local/bin/webstorm")
        );
        assert_eq!(cfg.opener.editor_app.as_deref(), Some("WebStorm"));
        assert_eq!(
            cfg.opener.editor_args.as_deref(),
            Some(
                &[
                    "--line".to_string(),
                    "{line}".to_string(),
                    "--column".to_string(),
                    "{col}".to_string(),
                    "{path}".to_string(),
                ][..]
            )
        );
        assert_eq!(
            cfg.opener.editor_dir_args.as_deref(),
            Some(&["{path}".to_string()][..])
        );

        let cfg2: Config = toml::from_str(
            r#"
[opener]
editor_reuse_window = false

[remote]
enabled = true
cache_dir = "/tmp/custom-rexkit-remote"

[remote.remote_hosts]
"devbox-nl" = ["/data", "/opt"]
"#,
        )
        .expect("parse remote config");
        assert!(!cfg2.opener.editor_reuse_window);
        assert!(cfg2.remote.enabled);
        assert_eq!(
            cfg2.remote.cache_dir.as_deref(),
            Some("/tmp/custom-rexkit-remote")
        );
        assert_eq!(
            cfg2.remote.remote_hosts.get("devbox-nl").map(Vec::as_slice),
            Some(&["/data".to_string(), "/opt".to_string()][..])
        );

        assert_eq!(EditorKind::parse("vscode"), EditorKind::Code);
        assert_eq!(EditorKind::parse("windsurf"), EditorKind::Windsurf);
        assert_eq!(EditorKind::parse("agy"), EditorKind::Antigravity);
        assert_eq!(EditorKind::parse("sublime"), EditorKind::Subl);
    }
}
