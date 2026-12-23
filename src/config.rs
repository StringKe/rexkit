use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub opener: OpenerConfig,
    pub companion: CompanionConfig,
    pub preview: PreviewConfig,
    pub hub: HubConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenerConfig {
    pub folder_action: FolderAction,
    pub folder_alt_action: FolderAction,
    pub editor: EditorKind,
    pub markdown_action: MarkdownAction,
    pub editor_bin: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderAction {
    Finder,
    Cursor,
    Code,
    RexTab,
    Open,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorKind {
    Cursor,
    Code,
    Zed,
    Open,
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
    pub poll_interval_secs: u64,
    pub summary_user_turns: usize,
    pub deliver_timeout_secs: u64,
    pub approval: ApprovalConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            opener: OpenerConfig::default(),
            companion: CompanionConfig::default(),
            preview: PreviewConfig::default(),
            hub: HubConfig::default(),
        }
    }
}

impl Default for OpenerConfig {
    fn default() -> Self {
        Self {
            folder_action: FolderAction::Finder,
            folder_alt_action: FolderAction::RexTab,
            editor: EditorKind::Cursor,
            markdown_action: MarkdownAction::Preview,
            editor_bin: None,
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
            poll_interval_secs: 15,
            summary_user_turns: 5,
            deliver_timeout_secs: 20,
            approval: ApprovalConfig::default(),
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
        if let Ok(v) = std::env::var("REXKIT_OPENER_FOLDER") {
            match v.trim().to_ascii_lowercase().as_str() {
                "finder" => self.opener.folder_action = FolderAction::Finder,
                "cursor" => self.opener.folder_action = FolderAction::Cursor,
                "code" => self.opener.folder_action = FolderAction::Code,
                "rex_tab" => self.opener.folder_action = FolderAction::RexTab,
                "open" => self.opener.folder_action = FolderAction::Open,
                _ => {}
            }
        }
        if let Ok(v) = std::env::var("REXKIT_OPENER_EDITOR") {
            match v.trim().to_ascii_lowercase().as_str() {
                "cursor" => self.opener.editor = EditorKind::Cursor,
                "code" => self.opener.editor = EditorKind::Code,
                "zed" => self.opener.editor = EditorKind::Zed,
                "open" => self.opener.editor = EditorKind::Open,
                _ => {}
            }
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
}
