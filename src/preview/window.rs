use crate::config::{Config, MarkdownAction, PreviewMode};
use crate::hub::{
    DiffAnnotateAddRequest, DiffSendBatchRequest, GateResolveRequest, HistoryResumeRequest,
    HistorySearchRequest, HubService,
};
use crate::opener::{HitTarget, ResolveContext, TargetKind, dispatch_target, resolve_input};
use crate::preview::ipc::{
    BindOutcome, PreviewRequest, PreviewResult, bind_ipc_listener, spawn_ipc_server,
};
use crate::preview::render::{decode_base64, lookup_asset, read_local_media};
use crate::preview::watcher::FileWatcher;
use crate::rex_client::RexClient;
use anyhow::{Context, Result, anyhow};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Window, WindowBuilder};
use uuid::Uuid;
use wry::http::{Response, StatusCode, header};
use wry::{WebView, WebViewBuilder};

const CUSTOM_PROTOCOL: &str = "rexkit";
const START_URL: &str = "rexkit://localhost/index.html";

#[derive(Debug)]
enum UserEvent {
    OpenRequest {
        req: PreviewRequest,
        reply: Option<mpsc::SyncSender<PreviewResult>>,
    },
    FileChanged(PathBuf),
    HubSnapshotReady {
        tab_id: String,
        snapshot: Value,
    },
    HubSnapshotError {
        tab_id: String,
        error: String,
    },
    HubHistoryReady {
        tab_id: String,
        data: Value,
    },
    DiffSnapshotReady {
        tab_id: String,
        snapshot: Value,
    },
    DiffSnapshotError {
        tab_id: String,
        error: String,
    },
    Toast {
        message: String,
        kind: String,
    },
    Frontend(FrontendMessage),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FrontendMessage {
    Ready,
    SetPin {
        pin: bool,
    },
    SetTitle {
        title: String,
    },
    OpenInEditor {
        path: String,
    },
    RevealInFinder {
        path: String,
    },
    OpenLink {
        href: String,
        base_dir: Option<String>,
        #[serde(default)]
        alt: bool,
    },
    OpenMermaidTab {
        code: String,
        title: String,
    },
    OpenDiffTab {
        path: String,
        #[serde(default)]
        base_ref: Option<String>,
        #[serde(default)]
        target_agent: Option<String>,
    },
    HubRefresh {
        tab_id: String,
    },
    HubFocus {
        session_id: String,
        block_id: String,
    },
    HubSearchHistory {
        tab_id: String,
        query: String,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        refresh: bool,
    },
    HubResumeHistory {
        session_id: String,
        #[serde(default)]
        in_split: bool,
    },
    HubResolveGate {
        tab_id: String,
        gate_id: String,
        resolution: String,
    },
    DiffRefresh {
        tab_id: String,
        path: String,
        #[serde(default)]
        base_ref: Option<String>,
    },
    DiffAnnotateAdd {
        tab_id: String,
        repo_root: String,
        file_path: String,
        start_line: usize,
        end_line: usize,
        comment: String,
        #[serde(default)]
        base_ref: Option<String>,
    },
    DiffAnnotateResolve {
        tab_id: String,
        id: i64,
        resolved: bool,
        repo_root: String,
        #[serde(default)]
        base_ref: Option<String>,
    },
    DiffAnnotateClear {
        tab_id: String,
        repo_root: String,
        #[serde(default)]
        resolved_only: bool,
        #[serde(default)]
        base_ref: Option<String>,
    },
    DiffSendBatch {
        tab_id: String,
        repo_root: String,
        target_agent: String,
        #[serde(default)]
        resolve_after_send: bool,
        #[serde(default)]
        base_ref: Option<String>,
    },
    ExportFile {
        filename: String,
        content_type: String,
        data: String,
    },
    TabClosed {
        tab_id: String,
        path: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct TabRecord {
    id: String,
    canonical_path: Option<PathBuf>,
    watched: bool,
}

struct WindowState {
    cfg: Config,
    ready: bool,
    pinned: bool,
    pending_js: Vec<String>,
    tabs: HashMap<String, TabRecord>,
    hub_tab_id: Option<String>,
    watcher: Arc<FileWatcher>,
    proxy: EventLoopProxy<UserEvent>,
}

impl WindowState {
    fn push_js(&mut self, webview: &WebView, payload: &Value) {
        let Ok(json_str) = serde_json::to_string(payload) else {
            return;
        };
        let script = format!("window.__rexkitReceive && window.__rexkitReceive({json_str});");
        if self.ready {
            let _ = webview.evaluate_script(&script);
        } else {
            self.pending_js.push(script);
        }
    }

    fn flush_pending(&mut self, webview: &WebView) {
        self.ready = true;
        let init = json!({ "type": "init_state", "pin": self.pinned });
        let init_script = format!(
            "window.__rexkitReceive && window.__rexkitReceive({});",
            serde_json::to_string(&init).unwrap_or_else(|_| "{}".into())
        );
        let _ = webview.evaluate_script(&init_script);
        for script in self.pending_js.drain(..) {
            let _ = webview.evaluate_script(&script);
        }
    }

    fn handle_open_request(
        &mut self,
        req: PreviewRequest,
        window: &Window,
        webview: &WebView,
    ) -> PreviewResult {
        bring_window_to_front(window);

        match req {
            PreviewRequest::Focus => PreviewResult::ok("", "focus"),
            PreviewRequest::MarkdownFile {
                path,
                anchor,
                title,
                watch,
                pin,
                ..
            } => {
                let canon = canonicalize_or_self(&path);
                let content = match fs::read_to_string(&canon) {
                    Ok(c) => c,
                    Err(err) => {
                        return PreviewResult::err(
                            "markdown_file",
                            format!("无法读取文件 {}: {err}", path.display()),
                        );
                    }
                };

                if pin {
                    self.pinned = true;
                    window.set_always_on_top(true);
                }

                let existing_id = self
                    .tabs
                    .values()
                    .find(|t| t.canonical_path.as_ref() == Some(&canon))
                    .map(|t| t.id.clone());

                let tab_id = existing_id.unwrap_or_else(|| format!("md-{}", short_id()));
                let should_watch = watch && self.cfg.preview.watch_files;

                if !self.tabs.contains_key(&tab_id) {
                    let watched = if should_watch {
                        self.watcher.watch(&canon).is_ok()
                    } else {
                        false
                    };
                    self.tabs.insert(
                        tab_id.clone(),
                        TabRecord {
                            id: tab_id.clone(),
                            canonical_path: Some(canon.clone()),
                            watched,
                        },
                    );
                }

                let resolved_title = title.unwrap_or_else(|| {
                    canon
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Markdown")
                        .to_string()
                });

                self.push_js(
                    webview,
                    &json!({
                        "type": "open_tab",
                        "pin": self.pinned,
                        "tab": {
                            "id": tab_id,
                            "mode": "markdown_file",
                            "title": resolved_title,
                            "path": canon.to_string_lossy(),
                            "anchor": anchor,
                            "watch": should_watch,
                            "content": content,
                        }
                    }),
                );

                PreviewResult {
                    ok: true,
                    tab_id,
                    mode: "markdown_file".into(),
                    url: Some(START_URL.into()),
                    message: None,
                }
            }
            PreviewRequest::MarkdownContent {
                content,
                title,
                pin,
                ..
            } => {
                if pin {
                    self.pinned = true;
                    window.set_always_on_top(true);
                }
                let tab_id = format!("mdc-{}", short_id());
                self.tabs.insert(
                    tab_id.clone(),
                    TabRecord {
                        id: tab_id.clone(),
                        canonical_path: None,
                        watched: false,
                    },
                );
                self.push_js(
                    webview,
                    &json!({
                        "type": "open_tab",
                        "pin": self.pinned,
                        "tab": {
                            "id": tab_id,
                            "mode": "markdown_content",
                            "title": title,
                            "content": content,
                        }
                    }),
                );
                PreviewResult {
                    ok: true,
                    tab_id,
                    mode: "markdown_content".into(),
                    url: Some(START_URL.into()),
                    message: None,
                }
            }
            PreviewRequest::Mermaid { code, title, pin, .. } => {
                if pin {
                    self.pinned = true;
                    window.set_always_on_top(true);
                }
                let tab_id = format!("mmd-{}", short_id());
                self.tabs.insert(
                    tab_id.clone(),
                    TabRecord {
                        id: tab_id.clone(),
                        canonical_path: None,
                        watched: false,
                    },
                );
                self.push_js(
                    webview,
                    &json!({
                        "type": "open_tab",
                        "pin": self.pinned,
                        "tab": {
                            "id": tab_id,
                            "mode": "mermaid",
                            "title": title,
                            "content": code,
                        }
                    }),
                );
                PreviewResult {
                    ok: true,
                    tab_id,
                    mode: "mermaid".into(),
                    url: Some(START_URL.into()),
                    message: None,
                }
            }
            PreviewRequest::HubDashboard { pin, .. } => {
                if pin {
                    self.pinned = true;
                    window.set_always_on_top(true);
                }
                let tab_id = self
                    .hub_tab_id
                    .clone()
                    .filter(|id| self.tabs.contains_key(id))
                    .unwrap_or_else(|| format!("hub-{}", short_id()));
                self.hub_tab_id = Some(tab_id.clone());
                self.tabs.entry(tab_id.clone()).or_insert_with(|| TabRecord {
                    id: tab_id.clone(),
                    canonical_path: None,
                    watched: false,
                });

                self.push_js(
                    webview,
                    &json!({
                        "type": "open_tab",
                        "pin": self.pinned,
                        "tab": {
                            "id": tab_id,
                            "mode": "hub_dashboard",
                            "title": "Rex Hub 四态态势",
                        }
                    }),
                );

                spawn_hub_refresh(self.cfg.clone(), tab_id.clone(), self.proxy.clone());

                PreviewResult {
                    ok: true,
                    tab_id,
                    mode: "hub_dashboard".into(),
                    url: Some(START_URL.into()),
                    message: None,
                }
            }
            PreviewRequest::DiffReview {
                path,
                base_ref,
                target_agent,
                title,
                pin,
                ..
            } => {
                if pin {
                    self.pinned = true;
                    window.set_always_on_top(true);
                }
                let canon = canonicalize_or_self(&path);
                let existing_id = self
                    .tabs
                    .values()
                    .find(|t| t.id.starts_with("diff-") && t.canonical_path.as_ref() == Some(&canon))
                    .map(|t| t.id.clone());
                let tab_id = existing_id.unwrap_or_else(|| format!("diff-{}", short_id()));
                self.tabs.entry(tab_id.clone()).or_insert_with(|| TabRecord {
                    id: tab_id.clone(),
                    canonical_path: Some(canon.clone()),
                    watched: false,
                });

                let resolved_title = title.unwrap_or_else(|| {
                    let name = canon
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Diff");
                    format!("Diff · {name}")
                });

                self.push_js(
                    webview,
                    &json!({
                        "type": "open_tab",
                        "pin": self.pinned,
                        "tab": {
                            "id": tab_id,
                            "mode": "diff_review",
                            "title": resolved_title,
                            "path": canon.to_string_lossy(),
                            "base_ref": base_ref,
                            "target_agent": target_agent,
                        }
                    }),
                );

                spawn_diff_refresh(
                    self.cfg.clone(),
                    tab_id.clone(),
                    canon.to_string_lossy().into_owned(),
                    base_ref,
                    self.proxy.clone(),
                );

                PreviewResult {
                    ok: true,
                    tab_id,
                    mode: "diff_review".into(),
                    url: Some(START_URL.into()),
                    message: None,
                }
            }
        }
    }

    fn handle_file_changed(&mut self, changed_path: &Path, webview: &WebView) {
        let canon = canonicalize_or_self(changed_path);
        let matching_tabs: Vec<String> = self
            .tabs
            .values()
            .filter(|t| t.watched && t.canonical_path.as_ref() == Some(&canon))
            .map(|t| t.id.clone())
            .collect();
        if matching_tabs.is_empty() {
            return;
        }
        let Ok(content) = fs::read_to_string(&canon) else {
            return;
        };
        for tab_id in matching_tabs {
            self.push_js(
                webview,
                &json!({
                    "type": "update_markdown",
                    "tab_id": tab_id,
                    "content": content,
                }),
            );
        }
    }

    fn handle_frontend_message(
        &mut self,
        msg: FrontendMessage,
        window: &Window,
        webview: &WebView,
    ) {
        match msg {
            FrontendMessage::Ready => {
                self.flush_pending(webview);
            }
            FrontendMessage::SetPin { pin } => {
                self.pinned = pin;
                window.set_always_on_top(pin);
            }
            FrontendMessage::SetTitle { title } => {
                window.set_title(&title);
            }
            FrontendMessage::OpenInEditor { path } => {
                let mut cfg = self.cfg.clone();
                cfg.opener.markdown_action = MarkdownAction::Editor;
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    let p = PathBuf::from(&path);
                    let cwd = p
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| PathBuf::from("."));
                    let ctx = ResolveContext::from_cwd(cwd);
                    if let Some(HitTarget::Path(target)) = resolve_input(&path, &ctx) {
                        if let Err(err) = dispatch_target(&target, false, &cfg, None, false) {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("编辑器打开失败: {err}"),
                                kind: "error".into(),
                            });
                        }
                    } else {
                        let _ = open_external_url(&path);
                    }
                });
            }
            FrontendMessage::RevealInFinder { path } => {
                thread::spawn(move || {
                    #[cfg(target_os = "macos")]
                    {
                        let _ = Command::new("/usr/bin/open")
                            .arg("-R")
                            .arg(&path)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn();
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = open_external_url(&path);
                    }
                });
            }
            FrontendMessage::OpenLink {
                href,
                base_dir,
                alt,
            } => {
                if href.starts_with("http://")
                    || href.starts_with("https://")
                    || href.starts_with("mailto:")
                {
                    thread::spawn(move || {
                        let _ = open_external_url(&href);
                    });
                    return;
                }

                let cfg = self.cfg.clone();
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    let cwd = base_dir
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                        });
                    let ctx = ResolveContext::from_cwd(cwd);
                    match resolve_input(&href, &ctx) {
                        Some(HitTarget::Path(target)) => {
                            if target.kind == TargetKind::Markdown
                                && !alt
                                && cfg.opener.markdown_action == MarkdownAction::Preview
                            {
                                let _ = proxy.send_event(UserEvent::OpenRequest {
                                    req: PreviewRequest::MarkdownFile {
                                        path: target.path,
                                        anchor: target.anchor,
                                        title: None,
                                        watch: cfg.preview.watch_files,
                                        pin: false,
                                        mode: Some(PreviewMode::Window),
                                        session_id: None,
                                        block_id: None,
                                    },
                                    reply: None,
                                });
                            } else if let Err(err) =
                                dispatch_target(&target, alt, &cfg, None, false)
                            {
                                let _ = proxy.send_event(UserEvent::Toast {
                                    message: format!("打开链接失败: {err}"),
                                    kind: "error".into(),
                                });
                            }
                        }
                        Some(HitTarget::Mermaid { code, title, .. }) => {
                            let _ = proxy.send_event(UserEvent::OpenRequest {
                                req: PreviewRequest::Mermaid {
                                    code,
                                    title: title.unwrap_or_else(|| "Mermaid 图表".into()),
                                    pin: false,
                                    mode: Some(PreviewMode::Window),
                                    session_id: None,
                                    block_id: None,
                                },
                                reply: None,
                            });
                        }
                        Some(HitTarget::PassthroughUrl(url)) => {
                            let _ = open_external_url(&url);
                        }
                        Some(HitTarget::MissingPath(_)) | None => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("未找到目标: {href}"),
                                kind: "error".into(),
                            });
                        }
                    }
                });
            }
            FrontendMessage::OpenMermaidTab { code, title } => {
                let _ = self.handle_open_request(
                    PreviewRequest::Mermaid {
                        code,
                        title,
                        pin: false,
                        mode: Some(PreviewMode::Window),
                        session_id: None,
                        block_id: None,
                    },
                    window,
                    webview,
                );
            }
            FrontendMessage::OpenDiffTab {
                path,
                base_ref,
                target_agent,
            } => {
                let _ = self.handle_open_request(
                    PreviewRequest::DiffReview {
                        path: PathBuf::from(path),
                        base_ref,
                        target_agent,
                        title: None,
                        pin: false,
                        mode: Some(PreviewMode::Window),
                        session_id: None,
                        block_id: None,
                    },
                    window,
                    webview,
                );
            }
            FrontendMessage::HubRefresh { tab_id } => {
                spawn_hub_refresh(self.cfg.clone(), tab_id, self.proxy.clone());
            }
            FrontendMessage::HubFocus {
                session_id,
                block_id,
            } => {
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    if let Err(err) = RexClient::new().focus_block(&session_id, &block_id) {
                        let _ = proxy.send_event(UserEvent::Toast {
                            message: format!("跳转 Rex 失败: {err}"),
                            kind: "error".into(),
                        });
                    }
                });
            }
            FrontendMessage::HubSearchHistory {
                tab_id,
                query,
                agent,
                refresh,
            } => {
                let cfg = self.cfg.clone();
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    let result = (|| -> Result<Value> {
                        let svc = HubService::new(cfg)?;
                        let resp = svc.history_search(HistorySearchRequest {
                            query,
                            agent: agent.filter(|s| !s.is_empty() && s != "all"),
                            repo_filter: None,
                            limit: Some(60),
                            refresh,
                        })?;
                        Ok(serde_json::to_value(resp)?)
                    })();
                    match result {
                        Ok(data) => {
                            let _ = proxy.send_event(UserEvent::HubHistoryReady { tab_id, data });
                        }
                        Err(err) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("历史检索失败: {err}"),
                                kind: "error".into(),
                            });
                        }
                    }
                });
            }
            FrontendMessage::HubResumeHistory {
                session_id,
                in_split,
            } => {
                let cfg = self.cfg.clone();
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    match HubService::new(cfg).and_then(|svc| {
                        svc.history_resume(HistoryResumeRequest {
                            session_id: session_id.clone(),
                            in_split,
                            target_session: None,
                        })
                    }) {
                        Ok(_) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("已在 Rex 恢复会话 {session_id}"),
                                kind: "info".into(),
                            });
                        }
                        Err(err) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("恢复会话失败: {err}"),
                                kind: "error".into(),
                            });
                        }
                    }
                });
            }
            FrontendMessage::HubResolveGate {
                tab_id,
                gate_id,
                resolution,
            } => {
                let cfg = self.cfg.clone();
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    match HubService::new(cfg.clone()).and_then(|svc| {
                        svc.gate_resolve(GateResolveRequest {
                            gate_id: gate_id.clone(),
                            resolution,
                            resolved_by: Some("preview-ui".into()),
                        })
                    }) {
                        Ok(resp) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("Gate {} 已处理 ({})", gate_id, resp.status),
                                kind: "info".into(),
                            });
                            spawn_hub_refresh(cfg, tab_id, proxy);
                        }
                        Err(err) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("处理 Gate 失败: {err}"),
                                kind: "error".into(),
                            });
                        }
                    }
                });
            }
            FrontendMessage::DiffRefresh {
                tab_id,
                path,
                base_ref,
            } => {
                spawn_diff_refresh(self.cfg.clone(), tab_id, path, base_ref, self.proxy.clone());
            }
            FrontendMessage::DiffAnnotateAdd {
                tab_id,
                repo_root,
                file_path,
                start_line,
                end_line,
                comment,
                base_ref,
            } => {
                let cfg = self.cfg.clone();
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    match HubService::new(cfg.clone()).and_then(|svc| {
                        svc.diff_annotate_add(DiffAnnotateAddRequest {
                            repo_root: PathBuf::from(&repo_root),
                            file_path,
                            start_line,
                            end_line,
                            comment,
                        })
                    }) {
                        Ok(ann) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("已保存批注 #{}", ann.id),
                                kind: "info".into(),
                            });
                            spawn_diff_refresh(cfg, tab_id, repo_root, base_ref, proxy);
                        }
                        Err(err) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("添加批注失败: {err}"),
                                kind: "error".into(),
                            });
                        }
                    }
                });
            }
            FrontendMessage::DiffAnnotateResolve {
                tab_id,
                id,
                resolved,
                repo_root,
                base_ref,
            } => {
                let cfg = self.cfg.clone();
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    match HubService::new(cfg.clone())
                        .and_then(|svc| svc.diff_annotate_resolve(id, resolved))
                    {
                        Ok(_) => {
                            spawn_diff_refresh(cfg, tab_id, repo_root, base_ref, proxy);
                        }
                        Err(err) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("更新批注状态失败: {err}"),
                                kind: "error".into(),
                            });
                        }
                    }
                });
            }
            FrontendMessage::DiffAnnotateClear {
                tab_id,
                repo_root,
                resolved_only,
                base_ref,
            } => {
                let cfg = self.cfg.clone();
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    match HubService::new(cfg.clone()).and_then(|svc| {
                        svc.diff_annotate_clear(Path::new(&repo_root), resolved_only)
                    }) {
                        Ok(n) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("已清理 {n} 条批注"),
                                kind: "info".into(),
                            });
                            spawn_diff_refresh(cfg, tab_id, repo_root, base_ref, proxy);
                        }
                        Err(err) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("清理批注失败: {err}"),
                                kind: "error".into(),
                            });
                        }
                    }
                });
            }
            FrontendMessage::DiffSendBatch {
                tab_id,
                repo_root,
                target_agent,
                resolve_after_send,
                base_ref,
            } => {
                let cfg = self.cfg.clone();
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    match HubService::new(cfg.clone()).and_then(|svc| {
                        svc.diff_send_batch(DiffSendBatchRequest {
                            repo_root: PathBuf::from(&repo_root),
                            target_agent: target_agent.clone(),
                            session: None,
                            resolve_after_send,
                        })
                    }) {
                        Ok(res) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!(
                                    "已批量发送 {} 条批注给 {}",
                                    res.annotation_count, target_agent
                                ),
                                kind: "info".into(),
                            });
                            spawn_diff_refresh(cfg, tab_id, repo_root, base_ref, proxy);
                        }
                        Err(err) => {
                            let _ = proxy.send_event(UserEvent::Toast {
                                message: format!("批量发送失败: {err}"),
                                kind: "error".into(),
                            });
                        }
                    }
                });
            }
            FrontendMessage::ExportFile {
                filename,
                content_type,
                data,
            } => {
                let proxy = self.proxy.clone();
                thread::spawn(move || match save_exported_file(&filename, &content_type, &data) {
                    Ok(Some(saved)) => {
                        let _ = proxy.send_event(UserEvent::Toast {
                            message: format!("已导出到 {}", saved.display()),
                            kind: "info".into(),
                        });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let _ = proxy.send_event(UserEvent::Toast {
                            message: format!("导出失败: {err}"),
                            kind: "error".into(),
                        });
                    }
                });
            }
            FrontendMessage::TabClosed { tab_id, path } => {
                if let Some(record) = self.tabs.remove(&tab_id) {
                    if record.watched {
                        if let Some(p) = record.canonical_path {
                            self.watcher.unwatch(&p);
                        }
                    }
                } else if let Some(p) = path {
                    self.watcher.unwatch(Path::new(&p));
                }
                if self.hub_tab_id.as_deref() == Some(&tab_id) {
                    self.hub_tab_id = None;
                }
            }
        }
    }
}

/// Launch the singleton native macOS multi-tab preview window (`tao` + `wry`).
pub fn run_preview_window(cfg: Config) -> Result<()> {
    let socket_path = Config::preview_socket_path();
    let BindOutcome::Bound { listener, guard } = bind_ipc_listener(&socket_path)? else {
        return Ok(());
    };

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("RexKit Preview")
        .with_inner_size(LogicalSize::new(
            cfg.preview.width as f64,
            cfg.preview.height as f64,
        ))
        .with_min_inner_size(LogicalSize::new(680.0, 460.0))
        .with_always_on_top(cfg.preview.always_on_top)
        .build(&event_loop)
        .context("failed to create preview window")?;

    let ipc_proxy = proxy.clone();
    let webview = WebViewBuilder::new()
        .with_custom_protocol(CUSTOM_PROTOCOL.into(), move |_webview_id, request| {
            handle_protocol_request(request)
        })
        .with_ipc_handler(move |request| {
            if let Ok(msg) = serde_json::from_str::<FrontendMessage>(request.body()) {
                let _ = ipc_proxy.send_event(UserEvent::Frontend(msg));
            }
        })
        .with_navigation_handler(|uri| {
            if uri.starts_with("rexkit://") || uri == "about:blank" {
                true
            } else {
                let owned = uri.to_string();
                thread::spawn(move || {
                    let _ = open_external_url(&owned);
                });
                false
            }
        })
        .with_url(START_URL)
        .build(&window)
        .context("failed to build WKWebView for preview window")?;

    let watch_proxy = proxy.clone();
    let watcher = Arc::new(FileWatcher::new(Duration::from_millis(120), move |path| {
        let _ = watch_proxy.send_event(UserEvent::FileChanged(path));
    })?);

    let srv_proxy = proxy.clone();
    let _ipc_thread = spawn_ipc_server(listener, move |req| {
        let (tx, rx) = mpsc::sync_channel::<PreviewResult>(1);
        if srv_proxy
            .send_event(UserEvent::OpenRequest {
                req,
                reply: Some(tx),
            })
            .is_err()
        {
            return PreviewResult::err("ipc", "preview window event loop closed");
        }
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| PreviewResult::err("ipc", "timed out waiting for preview window"))
    });

    let mut state = WindowState {
        pinned: cfg.preview.always_on_top,
        cfg,
        ready: false,
        pending_js: Vec::new(),
        tabs: HashMap::new(),
        hub_tab_id: None,
        watcher,
        proxy,
    };

    let mut socket_guard = Some(guard);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                socket_guard.take();
                *control_flow = ControlFlow::Exit;
            }
            Event::LoopDestroyed => {
                socket_guard.take();
            }
            Event::UserEvent(user_event) => match user_event {
                UserEvent::OpenRequest { req, reply } => {
                    let res = state.handle_open_request(req, &window, &webview);
                    if let Some(tx) = reply {
                        let _ = tx.send(res);
                    }
                }
                UserEvent::FileChanged(path) => {
                    state.handle_file_changed(&path, &webview);
                }
                UserEvent::HubSnapshotReady { tab_id, snapshot } => {
                    state.push_js(
                        &webview,
                        &json!({
                            "type": "hub_snapshot",
                            "tab_id": tab_id,
                            "snapshot": snapshot,
                        }),
                    );
                }
                UserEvent::HubSnapshotError { tab_id, error } => {
                    state.push_js(
                        &webview,
                        &json!({
                            "type": "hub_error",
                            "tab_id": tab_id,
                            "error": error,
                        }),
                    );
                }
                UserEvent::HubHistoryReady { tab_id, data } => {
                    state.push_js(
                        &webview,
                        &json!({
                            "type": "hub_history",
                            "tab_id": tab_id,
                            "data": data,
                        }),
                    );
                }
                UserEvent::DiffSnapshotReady { tab_id, snapshot } => {
                    state.push_js(
                        &webview,
                        &json!({
                            "type": "diff_snapshot",
                            "tab_id": tab_id,
                            "snapshot": snapshot,
                        }),
                    );
                }
                UserEvent::DiffSnapshotError { tab_id, error } => {
                    state.push_js(
                        &webview,
                        &json!({
                            "type": "diff_error",
                            "tab_id": tab_id,
                            "error": error,
                        }),
                    );
                }
                UserEvent::Toast { message, kind } => {
                    state.push_js(
                        &webview,
                        &json!({
                            "type": "toast",
                            "message": message,
                            "kind": kind,
                        }),
                    );
                }
                UserEvent::Frontend(msg) => {
                    state.handle_frontend_message(msg, &window, &webview);
                }
            },
            _ => {}
        }
    });
}

fn handle_protocol_request(
    request: wry::http::Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    let uri = request.uri();
    let path = uri.path();

    if path == "/local-file" {
        if let Some(query) = uri.query()
            && let Some(raw_path) = parse_query_param(query, "path")
            && let Some((mime, bytes)) = read_local_media(Path::new(&raw_path))
        {
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .body(Cow::Owned(bytes))
                .unwrap();
        }
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Cow::Borrowed(b"Not Found" as &[u8]))
            .unwrap();
    }

    if let Some((mime, bytes)) = lookup_asset(path) {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .body(Cow::Borrowed(bytes))
            .unwrap();
    }

    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Cow::Borrowed(b"Not Found" as &[u8]))
        .unwrap()
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut iter = pair.splitn(2, '=');
        let k = iter.next()?;
        let v = iter.next().unwrap_or("");
        if k == key {
            return Some(percent_decode_str(v).decode_utf8_lossy().into_owned());
        }
    }
    None
}

fn spawn_hub_refresh(cfg: Config, tab_id: String, proxy: EventLoopProxy<UserEvent>) {
    thread::spawn(move || {
        let result = (|| -> Result<Value> {
            let svc = HubService::new(cfg)?;
            let snap = svc.dashboard_snapshot()?;
            Ok(serde_json::to_value(snap)?)
        })();
        match result {
            Ok(snapshot) => {
                let _ = proxy.send_event(UserEvent::HubSnapshotReady { tab_id, snapshot });
            }
            Err(err) => {
                let _ = proxy.send_event(UserEvent::HubSnapshotError {
                    tab_id,
                    error: err.to_string(),
                });
            }
        }
    });
}

fn spawn_diff_refresh(
    cfg: Config,
    tab_id: String,
    path: String,
    base_ref: Option<String>,
    proxy: EventLoopProxy<UserEvent>,
) {
    thread::spawn(move || {
        let result = (|| -> Result<Value> {
            let svc = HubService::new(cfg)?;
            let snap = svc.diff_collect(&path, base_ref.as_deref())?;
            Ok(serde_json::to_value(snap)?)
        })();
        match result {
            Ok(snapshot) => {
                let _ = proxy.send_event(UserEvent::DiffSnapshotReady { tab_id, snapshot });
            }
            Err(err) => {
                let _ = proxy.send_event(UserEvent::DiffSnapshotError {
                    tab_id,
                    error: err.to_string(),
                });
            }
        }
    });
}

fn save_exported_file(filename: &str, content_type: &str, data: &str) -> Result<Option<PathBuf>> {
    let bytes = match content_type {
        "png" => decode_base64(data)?,
        _ => data.as_bytes().to_vec(),
    };

    let target = pick_save_destination(filename)?;
    let Some(dest) = target else {
        return Ok(None);
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&dest, bytes)
        .with_context(|| format!("failed to write exported file {}", dest.display()))?;
    Ok(Some(dest))
}

fn pick_save_destination(default_name: &str) -> Result<Option<PathBuf>> {
    #[cfg(target_os = "macos")]
    {
        let escaped = default_name.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "POSIX path of (choose file name with prompt \"导出文件\" default name \"{escaped}\")"
        );
        let out = Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .stdin(Stdio::null())
            .output();
        if let Ok(output) = out {
            if output.status.success() {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !path.is_empty() {
                    return Ok(Some(PathBuf::from(path)));
                }
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.contains("-128") || stderr.to_lowercase().contains("cancel") {
                    return Ok(None);
                }
            }
        }
    }

    let fallback_dir = dirs::download_dir()
        .or_else(dirs::home_dir)
        .ok_or_else(|| anyhow!("unable to resolve Downloads directory"))?;
    Ok(Some(fallback_dir.join(default_name)))
}

fn open_external_url(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let cmd = "/usr/bin/open";
    #[cfg(not(target_os = "macos"))]
    let cmd = "xdg-open";

    Command::new(cmd)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to execute `{cmd}` for {url}"))?;
    Ok(())
}

fn bring_window_to_front(window: &Window) {
    window.set_visible(true);
    window.set_minimized(false);
    window.set_focus();
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
        let app = NSRunningApplication::currentApplication();
        #[allow(deprecated)]
        let _ = app.activateWithOptions(
            NSApplicationActivationOptions::ActivateAllWindows
                | NSApplicationActivationOptions::ActivateIgnoringOtherApps,
        );
    }
}

fn canonicalize_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn short_id() -> String {
    Uuid::new_v4().to_string()[..8].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_query_param_decodes_utf8_and_spaces() {
        let q = "foo=1&path=%2Ftmp%2F%E6%B5%8B%E8%AF%95%20shot.png&bar=2";
        assert_eq!(
            parse_query_param(q, "path").as_deref(),
            Some("/tmp/测试 shot.png")
        );
        assert_eq!(parse_query_param(q, "foo").as_deref(), Some("1"));
        assert!(parse_query_param(q, "missing").is_none());
    }
}
