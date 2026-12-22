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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PreviewConfig {
    pub always_on_top: bool,
    pub width: u32,
    pub height: u32,
    pub watch_files: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HubConfig {
    pub poll_interval_secs: u64,
    pub summary_user_turns: usize,
    pub deliver_timeout_secs: u64,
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

    pub fn hub_db_path() -> PathBuf {
        Self::data_dir().join("hub.db")
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        Self::load_from(&path)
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
