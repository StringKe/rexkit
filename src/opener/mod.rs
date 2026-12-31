pub mod dispatch;
pub mod extract;
pub mod remote;
pub mod resolve;
pub mod utf16;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::rex_client::{find_git_root, BlockPathContext};

pub use dispatch::{
    dispatch_missing_path_in_context, dispatch_remote_in_context, dispatch_target,
    dispatch_target_in_context, editor_display_label, effective_folder_action,
    effective_markdown_action, plan_dispatch, plan_dispatch_in_context, plan_remote_dispatch,
    resolve_editor_cli,
};
pub use extract::{
    detect_at_utf16, detect_at_utf16_with_missing, extract_mermaid_blocks,
    resolve_missing_absolute_input, resolve_input, scan_paths,
};
pub use resolve::{
    classify_path, is_executable_binary, is_plain_text_file, normalize_path,
    parse_location_suffix, resolve_candidate,
};
pub use utf16::{byte_span_to_utf16_span, byte_to_utf16_offset, utf16_len, utf16_to_byte_offset};

/// Multi-level directory resolution context for a Rex terminal block or CLI invocation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolveContext {
    pub session_id: Option<String>,
    pub block_id: Option<String>,
    pub primary_cwd: Option<PathBuf>,
    pub candidate_cwds: Vec<PathBuf>,
    pub git_root: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

impl ResolveContext {
    pub fn from_cwd(cwd: PathBuf) -> Self {
        let git_root = find_git_root(&cwd);
        let mut candidate_cwds = vec![cwd.clone()];
        if let Some(ref gr) = git_root {
            if !candidate_cwds.contains(gr) {
                candidate_cwds.push(gr.clone());
            }
        }
        Self {
            session_id: None,
            block_id: None,
            primary_cwd: Some(cwd),
            candidate_cwds,
            git_root,
            home: dirs::home_dir(),
        }
    }

    pub fn current_dir() -> Self {
        match std::env::current_dir() {
            Ok(cwd) => Self::from_cwd(cwd),
            Err(_) => Self {
                home: dirs::home_dir(),
                ..Self::default()
            },
        }
    }

    pub fn with_home(mut self, home: PathBuf) -> Self {
        self.home = Some(home);
        self
    }

    pub fn with_candidate_cwd(mut self, cwd: PathBuf) -> Self {
        if !self.candidate_cwds.contains(&cwd) {
            self.candidate_cwds.push(cwd);
        }
        self
    }

    pub fn with_git_root(mut self, git_root: PathBuf) -> Self {
        if !self.candidate_cwds.contains(&git_root) {
            self.candidate_cwds.push(git_root.clone());
        }
        self.git_root = Some(git_root);
        self
    }
}

impl From<BlockPathContext> for ResolveContext {
    fn from(ctx: BlockPathContext) -> Self {
        Self {
            session_id: Some(ctx.session_id),
            block_id: Some(ctx.block_id),
            primary_cwd: ctx.primary_cwd,
            candidate_cwds: ctx.candidate_cwds,
            git_root: ctx.git_root,
            home: ctx.home.or_else(dirs::home_dir),
        }
    }
}

impl From<&BlockPathContext> for ResolveContext {
    fn from(ctx: &BlockPathContext) -> Self {
        Self {
            session_id: Some(ctx.session_id.clone()),
            block_id: Some(ctx.block_id.clone()),
            primary_cwd: ctx.primary_cwd.clone(),
            candidate_cwds: ctx.candidate_cwds.clone(),
            git_root: ctx.git_root.clone(),
            home: ctx.home.clone().or_else(dirs::home_dir),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Directory,
    Markdown,
    Code,
    Image,
    Pdf,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTarget {
    pub raw: String,
    pub path: PathBuf,
    pub kind: TargetKind,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub anchor: Option<String>,
    pub display: String,
    /// `(start_utf16, len_utf16)` matching macOS `CFRange { location, length }`.
    pub span_utf16: Option<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingPathTarget {
    pub raw: String,
    pub candidate_path: PathBuf,
    pub display: String,
    /// Nearest existing local directory ancestor (never bare `/`).
    pub existing_ancestor: Option<PathBuf>,
    /// True when `candidate_path.parent()` itself exists and is a directory.
    pub ancestor_is_parent: bool,
    /// `(start_utf16, len_utf16)` matching macOS `CFRange { location, length }`.
    pub span_utf16: (usize, usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HitTarget {
    Path(ResolvedTarget),
    MissingPath(MissingPathTarget),
    Mermaid {
        code: String,
        title: Option<String>,
        /// `(start_utf16, len_utf16)` matching macOS `CFRange { location, length }`.
        span_utf16: (usize, usize),
    },
    PassthroughUrl(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchOutcome {
    pub action: String,
    pub target: String,
    pub detail: Option<String>,
}
