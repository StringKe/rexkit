use crate::companion::overlay::OverlayAccent;
use crate::config::{Config, FolderAction, MarkdownAction};
use crate::opener::{
    HitTarget, MissingPathTarget, ResolvedTarget, TargetKind, editor_display_label,
    effective_folder_action, effective_markdown_action,
};

/// Decide whether `Cmd+LeftMouseDown` should be intercepted and consumed by `rexkit companion`.
///
/// Every resolved filesystem path (`HitTarget::Path`, including absolute `/...`, `~/...`,
/// `./...`, `../...`, bare relative paths, files, directories, and executables), every
/// high-confidence missing local path (`HitTarget::MissingPath`, opening its nearest existing
/// ancestor directory if present), and every Mermaid fenced block is intercepted; only standard
/// web/scheme URLs (`PassthroughUrl`) are passed through untouched to Rex.
pub fn should_intercept_target(target: &HitTarget) -> bool {
    matches!(
        target,
        HitTarget::Path(_) | HitTarget::MissingPath(_) | HitTarget::Mermaid { .. }
    )
}

/// Convert a [`MissingPathTarget`] with an existing local ancestor directory into a directory
/// [`ResolvedTarget`] suitable for dispatching via `opener::dispatch_target_in_context`.
pub fn missing_path_to_ancestor_target(missing: &MissingPathTarget) -> Option<ResolvedTarget> {
    let ancestor = missing.existing_ancestor.as_ref()?;
    Some(ResolvedTarget {
        raw: missing.raw.clone(),
        path: ancestor.clone(),
        kind: TargetKind::Directory,
        line: None,
        column: None,
        anchor: None,
        display: ancestor.display().to_string(),
        span_utf16: Some(missing.span_utf16),
    })
}

/// Format the concise hover badge text and accent style for a detected target.
pub fn format_tooltip(hit: &HitTarget, alt: bool, cfg: &Config) -> Option<(String, OverlayAccent)> {
    match hit {
        HitTarget::PassthroughUrl(_) => None,
        HitTarget::Mermaid { title, .. } => {
            let label = match title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(t) => format!("◈ {t}  [渲染 Mermaid]"),
                None => "◈ Mermaid 图表  [渲染 Mermaid]".to_string(),
            };
            Some((label, OverlayAccent::Mermaid))
        }
        HitTarget::Path(target) => {
            let action_badge = action_label_for_target(target, alt, cfg);
            let accent = match target.kind {
                TargetKind::Directory => OverlayAccent::Directory,
                TargetKind::Markdown => OverlayAccent::Markdown,
                TargetKind::Code => OverlayAccent::Code,
                TargetKind::Image | TargetKind::Pdf | TargetKind::File => OverlayAccent::File,
            };
            let display = shorten_home(&target.display);
            Some((format!("→ {display}  [{action_badge}]"), accent))
        }
        HitTarget::MissingPath(missing) => {
            let display = shorten_home(&missing.display);
            let label = if missing.existing_ancestor.is_some() {
                let action_badge = folder_action_label(alt, cfg);
                let dir_hint = if missing.ancestor_is_parent {
                    "打开父目录"
                } else {
                    "打开上级目录"
                };
                format!("⚠ {display} · 不存在  [{dir_hint} · {action_badge}]")
            } else {
                format!("⚠ {display}  [路径不存在]")
            };
            Some((label, OverlayAccent::Missing))
        }
    }
}

fn folder_action_label(alt: bool, cfg: &Config) -> String {
    match effective_folder_action(alt, cfg) {
        FolderAction::Finder => "Finder".to_string(),
        FolderAction::Editor => editor_display_label(&cfg.opener.editor, cfg),
        FolderAction::Cursor => "Cursor".to_string(),
        FolderAction::Code => "VS Code".to_string(),
        FolderAction::Zed => "Zed".to_string(),
        FolderAction::RexTab => "Rex Tab".to_string(),
        FolderAction::Open => "打开".to_string(),
    }
}

fn action_label_for_target(target: &ResolvedTarget, alt: bool, cfg: &Config) -> String {
    match target.kind {
        TargetKind::Directory => folder_action_label(alt, cfg),
        TargetKind::Markdown => match effective_markdown_action(alt, cfg) {
            MarkdownAction::Preview => "Markdown 预览".to_string(),
            MarkdownAction::Editor => editor_display_label(&cfg.opener.editor, cfg),
            MarkdownAction::Open => "打开".to_string(),
        },
        TargetKind::Code => editor_display_label(&cfg.opener.editor, cfg),
        TargetKind::File => {
            if crate::opener::is_executable_binary(&target.path) {
                "在 Finder 显示".to_string()
            } else {
                "打开".to_string()
            }
        }
        TargetKind::Image | TargetKind::Pdf => "预览".to_string(),
    }
}

fn shorten_home(display: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy();
        if !home_str.is_empty() && display.starts_with(home_str.as_ref()) {
            let rest = &display[home_str.len()..];
            if rest.is_empty() || rest.starts_with('/') {
                return format!("~{rest}");
            }
        }
    }
    display.to_string()
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{format_tooltip, missing_path_to_ancestor_target, should_intercept_target};
    use crate::companion::RexContextCache;
    use crate::companion::ax::{self, AxTerminalHit};
    use crate::companion::overlay::{
        self, OverlayModel, ScreenRect, current_generation, dispatch_overlay_hide,
        dispatch_overlay_show, init_main_overlay, screen_rect_from_cg,
    };
    use crate::config::Config;
    use crate::opener::{HitTarget, ResolveContext};
    use anyhow::{Result, anyhow};
    use core_foundation::base::{CFIndex, CFRelease};
    use core_foundation::runloop::{
        CFRunLoopAddSource, CFRunLoopGetMain, CFRunLoopRef, CFRunLoopSourceRef,
        kCFRunLoopCommonModes,
    };
    use core_graphics::geometry::CGPoint;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use objc2_foundation::MainThreadMarker;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::time::{Duration, Instant};

    type CGEventTapLocation = u32;
    type CGEventTapPlacement = u32;
    type CGEventTapOptions = u32;
    type CGEventMask = u64;
    type CGEventType = u32;
    type CGEventFlags = u64;
    type CGEventTapProxy = *mut c_void;
    type CGEventRef = *mut c_void;
    type CFMachPortRef = *mut c_void;

    const K_CG_HID_EVENT_TAP: CGEventTapLocation = 0;
    const K_CG_SESSION_EVENT_TAP: CGEventTapLocation = 1;
    const K_CG_HEAD_INSERT_EVENT_TAP: CGEventTapPlacement = 0;
    const K_CG_EVENT_TAP_OPTION_DEFAULT: CGEventTapOptions = 0;

    const K_CG_EVENT_LEFT_MOUSE_DOWN: CGEventType = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: CGEventType = 2;
    const K_CG_EVENT_MOUSE_MOVED: CGEventType = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: CGEventType = 6;
    const K_CG_EVENT_FLAGS_CHANGED: CGEventType = 12;
    const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: CGEventType = 0xFFFF_FFFE;
    const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: CGEventType = 0xFFFF_FFFF;

    const K_CG_EVENT_FLAG_MASK_ALTERNATE: CGEventFlags = 0x0008_0000;
    const K_CG_EVENT_FLAG_MASK_COMMAND: CGEventFlags = 0x0010_0000;
    const K_CG_EVENT_FLAG_MASK_CONTROL: CGEventFlags = 0x0004_0000;

    type CGEventTapCallBack = extern "C" fn(
        proxy: CGEventTapProxy,
        event_type: CGEventType,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventTapCreate(
            tap: CGEventTapLocation,
            place: CGEventTapPlacement,
            options: CGEventTapOptions,
            events_of_interest: CGEventMask,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> CFMachPortRef;
        fn CGEventTapEnable(tap: CFMachPortRef, enable: u8);
        fn CGEventGetFlags(event: CGEventRef) -> CGEventFlags;
        fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFMachPortCreateRunLoopSource(
            allocator: *const c_void,
            port: CFMachPortRef,
            order: CFIndex,
        ) -> CFRunLoopSourceRef;
    }

    #[derive(Debug, Clone)]
    struct HoverRequest {
        rex_pid: i32,
        point: CGPoint,
        alt_down: bool,
        generation: u64,
    }

    #[derive(Debug, Clone)]
    struct ActiveHit {
        target: HitTarget,
        rect: ScreenRect,
        query_point: CGPoint,
        session_id: Option<String>,
        block_id: Option<String>,
        updated_at: Instant,
    }

    #[derive(Debug)]
    struct ComputedHit {
        target: HitTarget,
        rect: ScreenRect,
        session_id: Option<String>,
        block_id: Option<String>,
    }

    #[derive(Debug)]
    struct DispatchJob {
        target: HitTarget,
        alt: bool,
        session_id: Option<String>,
        block_id: Option<String>,
    }

    struct TapShared {
        cfg: Config,
        cache: Arc<RexContextCache>,
        cmd_down: AtomicBool,
        alt_down: AtomicBool,
        suppress_next_mouse_up: AtomicBool,
        overlay_active: AtomicBool,
        hover_slot: Mutex<Option<HoverRequest>>,
        hover_cv: Condvar,
        active_hit: Mutex<Option<ActiveHit>>,
        dispatch_tx: mpsc::Sender<DispatchJob>,
        tap_port: Mutex<usize>, // stores CFMachPortRef as usize for Send+Sync
    }

    impl TapShared {
        fn set_tap_port(&self, port: CFMachPortRef) {
            if let Ok(mut guard) = self.tap_port.lock() {
                *guard = port as usize;
            }
        }

        fn reenable_tap(&self) {
            if let Ok(guard) = self.tap_port.lock() {
                let port = *guard as CFMachPortRef;
                if !port.is_null() {
                    unsafe {
                        CGEventTapEnable(port, 1);
                    }
                }
            }
        }

        fn clear_hit_and_hide(&self) {
            if let Ok(mut hit) = self.active_hit.lock() {
                *hit = None;
            }
            if self.overlay_active.swap(false, Ordering::SeqCst) {
                dispatch_overlay_hide();
            } else {
                overlay::bump_generation();
            }
        }

        fn schedule_hover(&self, rex_pid: i32, point: CGPoint, alt_down: bool) {
            let generation = current_generation();
            if let Ok(mut slot) = self.hover_slot.lock() {
                *slot = Some(HoverRequest {
                    rex_pid,
                    point,
                    alt_down,
                    generation,
                });
                self.hover_cv.notify_one();
            }
        }
    }

    fn compute_hit_at_point(
        rex_pid: i32,
        point: CGPoint,
        cfg: &Config,
        cache: &Arc<RexContextCache>,
        nonblocking_cache: bool,
    ) -> Option<ComputedHit> {
        let context_lines = if cfg.companion.intercept_mermaid {
            24
        } else {
            2
        };
        let ax_hit: AxTerminalHit = ax::hit_test_rex_pid(rex_pid, point, context_lines)?;

        let cached_ctx = if nonblocking_cache {
            cache.get_cached_nonblocking(
                ax_hit.window_title.as_deref(),
                ax_hit.block_label.as_deref(),
            )
        } else {
            cache.get_context_for_hit(
                ax_hit.window_title.as_deref(),
                ax_hit.block_label.as_deref(),
            )
        };

        let session_id = cached_ctx.as_ref().map(|c| c.context.session_id.clone());
        let block_id = cached_ctx.as_ref().map(|c| c.context.block_id.clone());
        let columns = cached_ctx.as_ref().and_then(|c| c.columns);
        let resolve_ctx = cached_ctx
            .map(|c| ResolveContext::from(c.context))
            .unwrap_or_else(|| ResolveContext {
                home: dirs::home_dir(),
                ..ResolveContext::default()
            });

        let target = crate::opener::detect_at_utf16_with_missing(
            &ax_hit.text_window,
            ax_hit.cursor_utf16,
            columns,
            &resolve_ctx,
            cfg.companion.intercept_mermaid,
        )?;

        let span = match &target {
            HitTarget::Path(resolved) => resolved.span_utf16,
            HitTarget::MissingPath(missing) => Some(missing.span_utf16),
            HitTarget::Mermaid { span_utf16, .. } => Some(*span_utf16),
            HitTarget::PassthroughUrl(_) => {
                return Some(ComputedHit {
                    target,
                    rect: ScreenRect::new(point.x, point.y, 1.0, 1.0),
                    session_id,
                    block_id,
                });
            }
        };

        let cg_rect = span
            .and_then(|s| ax_hit.bounds_for_relative_span(s))
            .unwrap_or_else(|| {
                core_graphics::geometry::CGRect::new(
                    &CGPoint::new(point.x - 24.0, point.y - 9.0),
                    &core_graphics::geometry::CGSize::new(48.0, 18.0),
                )
            });

        Some(ComputedHit {
            target,
            rect: screen_rect_from_cg(cg_rect),
            session_id,
            block_id,
        })
    }

    fn spawn_hover_worker(shared: Arc<TapShared>) {
        std::thread::Builder::new()
            .name("rexkit-companion-hover".into())
            .spawn(move || {
                let throttle = Duration::from_millis(shared.cfg.companion.hover_throttle_ms.max(8));
                let mut last_run = Instant::now() - throttle;

                loop {
                    let req = {
                        let mut guard = match shared.hover_slot.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        while guard.is_none() {
                            guard = match shared.hover_cv.wait(guard) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        guard.take()
                    };

                    let Some(mut req) = req else {
                        continue;
                    };

                    let elapsed = last_run.elapsed();
                    if elapsed < throttle {
                        std::thread::sleep(throttle - elapsed);
                        // Coalesce any newer cursor point that arrived during the throttle sleep.
                        if let Ok(mut guard) = shared.hover_slot.lock() {
                            if let Some(newer) = guard.take() {
                                req = newer;
                            }
                        }
                    }
                    last_run = Instant::now();

                    if !shared.cmd_down.load(Ordering::SeqCst)
                        || req.generation != current_generation()
                    {
                        continue;
                    }

                    let outcome = compute_hit_at_point(
                        req.rex_pid,
                        req.point,
                        &shared.cfg,
                        &shared.cache,
                        false,
                    );

                    if !shared.cmd_down.load(Ordering::SeqCst)
                        || req.generation != current_generation()
                    {
                        continue;
                    }

                    match outcome {
                        Some(ComputedHit {
                            target,
                            rect,
                            session_id,
                            block_id,
                        }) => {
                            if !should_intercept_target(&target) {
                                shared.clear_hit_and_hide();
                                continue;
                            }

                            if let Ok(mut active) = shared.active_hit.lock() {
                                *active = Some(ActiveHit {
                                    target: target.clone(),
                                    rect,
                                    query_point: req.point,
                                    session_id,
                                    block_id,
                                    updated_at: Instant::now(),
                                });
                            }

                            if shared.cfg.companion.hover_highlight {
                                if let Some((label, accent)) =
                                    format_tooltip(&target, req.alt_down, &shared.cfg)
                                {
                                    shared.overlay_active.store(true, Ordering::SeqCst);
                                    dispatch_overlay_show(OverlayModel {
                                        rect,
                                        label,
                                        accent,
                                        generation: req.generation,
                                    });
                                }
                            }
                        }
                        None => {
                            shared.clear_hit_and_hide();
                        }
                    }
                }
            })
            .expect("failed to spawn companion hover worker");
    }

    fn spawn_dispatch_worker(cfg: Config, rx: mpsc::Receiver<DispatchJob>) {
        std::thread::Builder::new()
            .name("rexkit-companion-dispatch".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job.target {
                        HitTarget::Path(resolved) => {
                            if let Err(err) = crate::opener::dispatch_target_in_context(
                                &resolved,
                                job.alt,
                                &cfg,
                                job.session_id.as_deref(),
                                job.block_id.as_deref(),
                                false,
                            ) {
                                tracing::warn!(
                                    path = %resolved.path.display(),
                                    error = %err,
                                    "companion failed to dispatch path target"
                                );
                            }
                        }
                        HitTarget::MissingPath(missing) => {
                            let remote_outcome = crate::opener::dispatch_missing_path_in_context(
                                &missing,
                                job.alt,
                                &cfg,
                                job.session_id.as_deref(),
                                job.block_id.as_deref(),
                                false,
                            );
                            match remote_outcome {
                                Ok(Some(_)) => {}
                                Err(err) => {
                                    tracing::warn!(
                                        path = %missing.candidate_path.display(),
                                        error = %err,
                                        "companion failed to dispatch remote missing path"
                                    );
                                }
                                Ok(None) => {
                                    if let Some(ancestor_target) =
                                        missing_path_to_ancestor_target(&missing)
                                    {
                                        if let Err(err) = crate::opener::dispatch_target_in_context(
                                            &ancestor_target,
                                            job.alt,
                                            &cfg,
                                            job.session_id.as_deref(),
                                            job.block_id.as_deref(),
                                            false,
                                        ) {
                                            tracing::warn!(
                                                path = %ancestor_target.path.display(),
                                                error = %err,
                                                "companion failed to open ancestor directory for missing path"
                                            );
                                        }
                                    } else {
                                        tracing::debug!(
                                            path = %missing.candidate_path.display(),
                                            "missing path has no existing local ancestor; ignoring click"
                                        );
                                    }
                                }
                            }
                        }
                        HitTarget::Mermaid { code, title, .. } => {
                            let opts = crate::preview::PreviewOpenOptions {
                                title,
                                session_id: job.session_id,
                                block_id: job.block_id,
                                ..Default::default()
                            };
                            if let Err(err) =
                                crate::preview::open_mermaid_with_opts(&code, opts, &cfg)
                            {
                                tracing::warn!(
                                    error = %err,
                                    "companion failed to open mermaid preview"
                                );
                            }
                        }
                        HitTarget::PassthroughUrl(_) => {}
                    }
                }
            })
            .expect("failed to spawn companion dispatch worker");
    }

    fn hit_matches_point(hit: &ActiveHit, pt: CGPoint) -> bool {
        if hit.updated_at.elapsed() > Duration::from_secs(5) {
            return false;
        }
        if hit.rect.contains_padded(pt.x, pt.y, 6.0) {
            return true;
        }
        let dx = hit.query_point.x - pt.x;
        let dy = hit.query_point.y - pt.y;
        (dx * dx + dy * dy).sqrt() <= 6.0
    }

    extern "C" fn event_tap_callback(
        _proxy: CGEventTapProxy,
        event_type: CGEventType,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef {
        if user_info.is_null() {
            return event;
        }
        let shared = unsafe { &*(user_info as *const TapShared) };

        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            tracing::warn!(
                event_type,
                "CGEventTap disabled by macOS; re-enabling automatically"
            );
            shared.reenable_tap();
            return event;
        }

        if event.is_null() {
            return event;
        }

        let flags = unsafe { CGEventGetFlags(event) };
        let cmd_down = (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0
            && (flags & K_CG_EVENT_FLAG_MASK_CONTROL) == 0;
        let alt_down = (flags & K_CG_EVENT_FLAG_MASK_ALTERNATE) != 0;

        match event_type {
            K_CG_EVENT_FLAGS_CHANGED => {
                let prev_cmd = shared.cmd_down.swap(cmd_down, Ordering::SeqCst);
                let prev_alt = shared.alt_down.swap(alt_down, Ordering::SeqCst);
                if !cmd_down {
                    if prev_cmd || shared.overlay_active.load(Ordering::SeqCst) {
                        shared.clear_hit_and_hide();
                    }
                } else if !prev_cmd || prev_alt != alt_down {
                    if let Some(rex_pid) = ax::is_rex_frontmost() {
                        let pt = unsafe { CGEventGetLocation(event) };
                        shared.schedule_hover(rex_pid, pt, alt_down);
                    }
                }
                event
            }
            K_CG_EVENT_MOUSE_MOVED => {
                shared.cmd_down.store(cmd_down, Ordering::SeqCst);
                shared.alt_down.store(alt_down, Ordering::SeqCst);

                if !cmd_down {
                    if shared.overlay_active.load(Ordering::SeqCst) {
                        shared.clear_hit_and_hide();
                    }
                    return event;
                }

                let Some(rex_pid) = ax::is_rex_frontmost() else {
                    if shared.overlay_active.load(Ordering::SeqCst) {
                        shared.clear_hit_and_hide();
                    }
                    return event;
                };

                let pt = unsafe { CGEventGetLocation(event) };
                // Immediately hide stale highlight once the cursor leaves the active hit bounds.
                let still_inside = shared
                    .active_hit
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|h| hit_matches_point(h, pt)))
                    .unwrap_or(false);
                if !still_inside && shared.overlay_active.load(Ordering::SeqCst) {
                    shared.clear_hit_and_hide();
                }

                shared.schedule_hover(rex_pid, pt, alt_down);
                event
            }
            K_CG_EVENT_LEFT_MOUSE_DRAGGED => {
                if shared.overlay_active.load(Ordering::SeqCst) {
                    shared.clear_hit_and_hide();
                }
                event
            }
            K_CG_EVENT_LEFT_MOUSE_DOWN => {
                shared.cmd_down.store(cmd_down, Ordering::SeqCst);
                shared.alt_down.store(alt_down, Ordering::SeqCst);

                if !cmd_down {
                    return event;
                }
                let Some(rex_pid) = ax::is_rex_frontmost() else {
                    return event;
                };

                let pt = unsafe { CGEventGetLocation(event) };

                // 1. Check fresh cached hover hit first (zero IPC!).
                let mut matched = shared.active_hit.lock().ok().and_then(|g| {
                    g.as_ref()
                        .filter(|h| hit_matches_point(h, pt))
                        .map(|h| (h.target.clone(), h.session_id.clone(), h.block_id.clone()))
                });

                // 2. Fast timeout-bounded fallback if user pressed Cmd+Click before hover settled.
                if matched.is_none() {
                    if let Some(hit) =
                        compute_hit_at_point(rex_pid, pt, &shared.cfg, &shared.cache, true)
                    {
                        matched = Some((hit.target, hit.session_id, hit.block_id));
                    }
                }

                match matched {
                    Some((target, session_id, block_id)) if should_intercept_target(&target) => {
                        shared.suppress_next_mouse_up.store(true, Ordering::SeqCst);
                        shared.clear_hit_and_hide();
                        let _ = shared.dispatch_tx.send(DispatchJob {
                            target,
                            alt: alt_down,
                            session_id,
                            block_id,
                        });
                        std::ptr::null_mut()
                    }
                    _ => {
                        // PassthroughUrl or no hit: let Rex handle natively.
                        event
                    }
                }
            }
            K_CG_EVENT_LEFT_MOUSE_UP => {
                if shared.suppress_next_mouse_up.swap(false, Ordering::SeqCst) {
                    return std::ptr::null_mut();
                }
                event
            }
            _ => event,
        }
    }

    pub fn run_event_loop(cfg: Config, cache: Arc<RexContextCache>) -> Result<()> {
        let mtm = MainThreadMarker::new().ok_or_else(|| {
            anyhow!("rexkit companion must run on the main thread for macOS AppKit overlay")
        })?;

        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        init_main_overlay(mtm);

        let (dispatch_tx, dispatch_rx) = mpsc::channel();
        spawn_dispatch_worker(cfg.clone(), dispatch_rx);

        let shared = Arc::new(TapShared {
            cfg,
            cache,
            cmd_down: AtomicBool::new(false),
            alt_down: AtomicBool::new(false),
            suppress_next_mouse_up: AtomicBool::new(false),
            overlay_active: AtomicBool::new(false),
            hover_slot: Mutex::new(None),
            hover_cv: Condvar::new(),
            active_hit: Mutex::new(None),
            dispatch_tx,
            tap_port: Mutex::new(0),
        });

        spawn_hover_worker(Arc::clone(&shared));

        let mask: CGEventMask = (1u64 << K_CG_EVENT_LEFT_MOUSE_DOWN)
            | (1u64 << K_CG_EVENT_LEFT_MOUSE_UP)
            | (1u64 << K_CG_EVENT_MOUSE_MOVED)
            | (1u64 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
            | (1u64 << K_CG_EVENT_FLAGS_CHANGED);

        let user_info = Arc::into_raw(Arc::clone(&shared)) as *mut c_void;

        // Prefer kCGSessionEventTap; fall back to kCGHIDEventTap if session tap is unavailable.
        let mut tap_port = unsafe {
            CGEventTapCreate(
                K_CG_SESSION_EVENT_TAP,
                K_CG_HEAD_INSERT_EVENT_TAP,
                K_CG_EVENT_TAP_OPTION_DEFAULT,
                mask,
                event_tap_callback,
                user_info,
            )
        };
        if tap_port.is_null() {
            tap_port = unsafe {
                CGEventTapCreate(
                    K_CG_HID_EVENT_TAP,
                    K_CG_HEAD_INSERT_EVENT_TAP,
                    K_CG_EVENT_TAP_OPTION_DEFAULT,
                    mask,
                    event_tap_callback,
                    user_info,
                )
            };
        }

        if tap_port.is_null() {
            unsafe {
                let _ = Arc::from_raw(user_info as *const TapShared);
            }
            return Err(anyhow!(
                "failed to create macOS CGEventTap; grant Accessibility / Input Monitoring permission in System Settings"
            ));
        }

        shared.set_tap_port(tap_port);

        let run_loop_source =
            unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), tap_port, 0) };
        if run_loop_source.is_null() {
            unsafe {
                CFRelease(tap_port.cast());
                let _ = Arc::from_raw(user_info as *const TapShared);
            }
            return Err(anyhow!("failed to create CFRunLoopSource for CGEventTap"));
        }

        unsafe {
            let main_rl: CFRunLoopRef = CFRunLoopGetMain();
            CFRunLoopAddSource(main_rl, run_loop_source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap_port, 1);
        }

        tracing::info!("rexkit companion event tap active; listening for Cmd+Hover / Cmd+Click in Rex");

        app.run();

        // Cleanup if the NSApplication loop ever exits.
        unsafe {
            CFRelease(run_loop_source.cast());
            CFRelease(tap_port.cast());
            let _ = Arc::from_raw(user_info as *const TapShared);
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub use macos::run_event_loop;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn tooltip_formats_directory_primary_and_alt_actions() {
        let cfg = Config::default();
        let target = ResolvedTarget {
            raw: "./docs".into(),
            path: PathBuf::from("/tmp/docs"),
            kind: TargetKind::Directory,
            line: None,
            column: None,
            anchor: None,
            display: "/tmp/docs".into(),
            span_utf16: Some((0, 6)),
        };
        let (label, accent) = format_tooltip(&HitTarget::Path(target.clone()), false, &cfg).unwrap();
        assert_eq!(accent, OverlayAccent::Directory);
        assert!(label.contains("[Finder]"));

        let (alt_label, _) = format_tooltip(&HitTarget::Path(target), true, &cfg).unwrap();
        assert!(alt_label.contains("[Rex Tab]"));
    }

    #[test]
    fn tooltip_formats_markdown_and_mermaid_and_ignores_passthrough() {
        let cfg = Config::default();
        let md = ResolvedTarget {
            raw: "README.md#intro".into(),
            path: PathBuf::from("/tmp/README.md"),
            kind: TargetKind::Markdown,
            line: None,
            column: None,
            anchor: Some("intro".into()),
            display: "/tmp/README.md#intro".into(),
            span_utf16: Some((0, 15)),
        };
        let (md_label, md_accent) = format_tooltip(&HitTarget::Path(md), false, &cfg).unwrap();
        assert_eq!(md_accent, OverlayAccent::Markdown);
        assert!(md_label.contains("[Markdown 预览]"));

        let (mmd_label, mmd_accent) = format_tooltip(
            &HitTarget::Mermaid {
                code: "graph TD; A-->B;".into(),
                title: Some("Flow".into()),
                span_utf16: (0, 20),
            },
            false,
            &cfg,
        )
        .unwrap();
        assert_eq!(mmd_accent, OverlayAccent::Mermaid);
        assert!(mmd_label.contains("Flow"));
        assert!(mmd_label.contains("[渲染 Mermaid]"));

        assert!(format_tooltip(&HitTarget::PassthroughUrl("https://example.com".into()), false, &cfg).is_none());
    }

    #[test]
    fn should_intercept_all_paths_and_mermaid_but_passthrough_urls() {
        let abs_dir = HitTarget::Path(ResolvedTarget {
            raw: "/tmp".into(),
            path: PathBuf::from("/tmp"),
            kind: TargetKind::Directory,
            line: None,
            column: None,
            anchor: None,
            display: "/tmp".into(),
            span_utf16: Some((0, 4)),
        });
        let abs_file = HitTarget::Path(ResolvedTarget {
            raw: "/etc/hosts".into(),
            path: PathBuf::from("/etc/hosts"),
            kind: TargetKind::File,
            line: None,
            column: None,
            anchor: None,
            display: "/etc/hosts".into(),
            span_utf16: Some((0, 10)),
        });
        let mermaid = HitTarget::Mermaid {
            code: "graph LR; A-->B".into(),
            title: None,
            span_utf16: (0, 20),
        };
        let url = HitTarget::PassthroughUrl("https://example.com".into());

        assert!(should_intercept_target(&abs_dir));
        assert!(should_intercept_target(&abs_file));
        assert!(should_intercept_target(&mermaid));
        assert!(!should_intercept_target(&url));
    }

    #[test]
    fn tooltip_shows_reveal_in_finder_for_executable_binary() {
        let dir = tempfile::tempdir().unwrap();
        let bin_path = dir.path().join("demo-bin");
        // Mach-O 64-bit little-endian magic
        std::fs::write(&bin_path, b"\xCF\xFA\xED\xFE\x00\x00\x00\x00").unwrap();

        let cfg = Config::default();
        let target = ResolvedTarget {
            raw: "target/release/demo-bin".into(),
            path: bin_path.clone(),
            kind: TargetKind::File,
            line: None,
            column: None,
            anchor: None,
            display: bin_path.display().to_string(),
            span_utf16: Some((0, 23)),
        };
        let (label, _) = format_tooltip(&HitTarget::Path(target), false, &cfg).unwrap();
        assert!(label.contains("[在 Finder 显示]"), "got: {label}");
    }

    #[test]
    fn tooltip_and_dispatch_for_missing_path_targets() {
        let cfg = Config::default();

        let with_parent = MissingPathTarget {
            raw: "docs/design/not-yet-created.md".into(),
            candidate_path: PathBuf::from("/tmp/demo/docs/design/not-yet-created.md"),
            display: "/tmp/demo/docs/design/not-yet-created.md".into(),
            existing_ancestor: Some(PathBuf::from("/tmp/demo/docs/design")),
            ancestor_is_parent: true,
            span_utf16: (0, 30),
        };
        let hit_parent = HitTarget::MissingPath(with_parent.clone());
        assert!(should_intercept_target(&hit_parent));
        let (lbl, acc) = format_tooltip(&hit_parent, false, &cfg).unwrap();
        assert_eq!(acc, OverlayAccent::Missing);
        assert!(lbl.contains("不存在") && lbl.contains("[打开父目录 · Finder]"), "got: {lbl}");
        let (alt_lbl, _) = format_tooltip(&hit_parent, true, &cfg).unwrap();
        assert!(alt_lbl.contains("[打开父目录 · Rex Tab]"), "got: {alt_lbl}");

        let dir_target = missing_path_to_ancestor_target(&with_parent).unwrap();
        assert_eq!(dir_target.kind, TargetKind::Directory);
        assert_eq!(dir_target.path, PathBuf::from("/tmp/demo/docs/design"));

        let with_older_ancestor = MissingPathTarget {
            raw: "docs/future/sub/plan.md".into(),
            candidate_path: PathBuf::from("/tmp/demo/docs/future/sub/plan.md"),
            display: "/tmp/demo/docs/future/sub/plan.md".into(),
            existing_ancestor: Some(PathBuf::from("/tmp/demo/docs")),
            ancestor_is_parent: false,
            span_utf16: (0, 23),
        };
        let (anc_lbl, anc_acc) =
            format_tooltip(&HitTarget::MissingPath(with_older_ancestor), false, &cfg).unwrap();
        assert_eq!(anc_acc, OverlayAccent::Missing);
        assert!(anc_lbl.contains("[打开上级目录 · Finder]"), "got: {anc_lbl}");

        let no_ancestor = MissingPathTarget {
            raw: "/nonexistent-root-dir/a/b.md".into(),
            candidate_path: PathBuf::from("/nonexistent-root-dir/a/b.md"),
            display: "/nonexistent-root-dir/a/b.md".into(),
            existing_ancestor: None,
            ancestor_is_parent: false,
            span_utf16: (0, 28),
        };
        assert!(should_intercept_target(&HitTarget::MissingPath(no_ancestor.clone())));
        assert!(missing_path_to_ancestor_target(&no_ancestor).is_none());
        let (none_lbl, none_acc) =
            format_tooltip(&HitTarget::MissingPath(no_ancestor), false, &cfg).unwrap();
        assert_eq!(none_acc, OverlayAccent::Missing);
        assert!(none_lbl.contains("[路径不存在]"), "got: {none_lbl}");
    }

    #[test]
    fn tooltip_reflects_default_action_editor_and_custom_editor_label() {
        let mut cfg = Config::default();
        cfg.opener.default_action = crate::config::DefaultAction::Editor;
        cfg.opener.editor = crate::config::EditorKind::Custom("WebStorm".into());

        let dir = ResolvedTarget {
            raw: "./src".into(),
            path: PathBuf::from("/tmp/src"),
            kind: TargetKind::Directory,
            line: None,
            column: None,
            anchor: None,
            display: "/tmp/src".into(),
            span_utf16: Some((0, 5)),
        };
        let (dir_lbl, _) = format_tooltip(&HitTarget::Path(dir.clone()), false, &cfg).unwrap();
        assert!(dir_lbl.contains("[WebStorm]"), "got: {dir_lbl}");
        let (dir_alt_lbl, _) = format_tooltip(&HitTarget::Path(dir), true, &cfg).unwrap();
        assert!(dir_alt_lbl.contains("[Rex Tab]"), "got: {dir_alt_lbl}");

        let md = ResolvedTarget {
            raw: "README.md".into(),
            path: PathBuf::from("/tmp/README.md"),
            kind: TargetKind::Markdown,
            line: None,
            column: None,
            anchor: None,
            display: "/tmp/README.md".into(),
            span_utf16: Some((0, 9)),
        };
        let (md_lbl, _) = format_tooltip(&HitTarget::Path(md.clone()), false, &cfg).unwrap();
        assert!(md_lbl.contains("[WebStorm]"), "got: {md_lbl}");
        let (md_alt_lbl, _) = format_tooltip(&HitTarget::Path(md), true, &cfg).unwrap();
        assert!(md_alt_lbl.contains("[Markdown 预览]"), "got: {md_alt_lbl}");
    }
}
