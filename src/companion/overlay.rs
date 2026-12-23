/// Accent style for the hover underline & tooltip badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayAccent {
    Code,
    Directory,
    Markdown,
    Mermaid,
    File,
    Missing,
}

/// Platform-independent rectangle in macOS CG screen space (top-left origin of primary display).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl ScreenRect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains_padded(&self, px: f64, py: f64, pad: f64) -> bool {
        px >= self.x - pad
            && px <= self.x + self.width + pad
            && py >= self.y - pad
            && py <= self.y + self.height + pad
    }
}

/// Pure-math AppKit coordinate rect (bottom-left origin of primary display).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppKitRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Convert a CoreGraphics / AX screen rect (top-left primary-display origin) into an AppKit
/// `NSRect` (bottom-left primary-display origin).
///
/// Correctly handles multi-monitor layouts with negative X or negative Y coordinates.
pub fn cg_rect_to_appkit_rect(cg: ScreenRect, primary_screen_height: f64) -> AppKitRect {
    AppKitRect {
        x: cg.x,
        y: primary_screen_height - cg.y - cg.height,
        width: cg.width,
        height: cg.height,
    }
}

/// Computed layout for the combined transparent overlay panel in AppKit coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayLayout {
    pub panel_frame: AppKitRect,
    /// Local rect inside `panel_frame` for the underline bar.
    pub underline_local: AppKitRect,
    /// Local rect inside `panel_frame` for the tooltip pill background.
    pub pill_local: AppKitRect,
    /// Local rect inside `panel_frame` for the label text.
    pub text_local: AppKitRect,
}

const UNDERLINE_HEIGHT: f64 = 2.0;
const UNDERLINE_GAP: f64 = 4.0;
const PILL_PAD_X: f64 = 9.0;
const PILL_PAD_Y: f64 = 4.0;
const MARGIN: f64 = 6.0;

/// Compute the panel frame and local sub-rects for both the underline and the tooltip badge.
///
/// Places the pill below the underline by default, flipping above the hit rect when near the
/// bottom edge of `screen_visible`, and clamping horizontally within `screen_visible`.
pub fn compute_overlay_layout(
    hit_ns: AppKitRect,
    text_width: f64,
    text_height: f64,
    screen_visible: Option<AppKitRect>,
) -> OverlayLayout {
    let max_underline_w = screen_visible
        .map(|vis| (vis.width - MARGIN * 2.0).max(960.0))
        .unwrap_or(2400.0);
    let underline_w = hit_ns.width.clamp(16.0, max_underline_w);
    let underline_x = hit_ns.x;
    let underline_y = hit_ns.y - UNDERLINE_HEIGHT;

    let pill_w = (text_width + PILL_PAD_X * 2.0).clamp(48.0, 560.0);
    let pill_h = (text_height + PILL_PAD_Y * 2.0).clamp(22.0, 34.0);

    let mut pill_x = underline_x;
    let mut pill_y = underline_y - UNDERLINE_GAP - pill_h;

    if let Some(vis) = screen_visible {
        if pill_y < vis.y + MARGIN {
            pill_y = hit_ns.y + hit_ns.height + UNDERLINE_GAP;
        }
        let max_x = vis.x + vis.width - pill_w - MARGIN;
        let min_x = vis.x + MARGIN;
        if max_x >= min_x {
            pill_x = pill_x.clamp(min_x, max_x);
        }
    }

    let min_x = underline_x.min(pill_x) - 2.0;
    let min_y = underline_y.min(pill_y) - 2.0;
    let max_x = (underline_x + underline_w).max(pill_x + pill_w) + 2.0;
    let max_y = (underline_y + UNDERLINE_HEIGHT).max(pill_y + pill_h) + 2.0;

    let panel_frame = AppKitRect {
        x: min_x,
        y: min_y,
        width: (max_x - min_x).max(1.0),
        height: (max_y - min_y).max(1.0),
    };

    let underline_local = AppKitRect {
        x: underline_x - min_x,
        y: underline_y - min_y,
        width: underline_w,
        height: UNDERLINE_HEIGHT,
    };

    let pill_local = AppKitRect {
        x: pill_x - min_x,
        y: pill_y - min_y,
        width: pill_w,
        height: pill_h,
    };

    let text_local = AppKitRect {
        x: pill_local.x + PILL_PAD_X,
        y: pill_local.y + (pill_h - text_height) * 0.5,
        width: (pill_w - PILL_PAD_X * 2.0).max(1.0),
        height: text_height,
    };

    OverlayLayout {
        panel_frame,
        underline_local,
        pill_local,
        text_local,
    }
}

/// Truncate long display paths cleanly in the middle so the tooltip stays concise.
pub fn truncate_tooltip(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < 12 {
        return text.to_string();
    }
    let keep_head = max_chars * 2 / 5;
    let keep_tail = max_chars - keep_head - 1;
    let head: String = chars[..keep_head].iter().collect();
    let tail: String = chars[chars.len() - keep_tail..].iter().collect();
    format!("{head}…{tail}")
}

#[derive(Debug, Clone)]
pub struct OverlayModel {
    pub rect: ScreenRect,
    pub label: String,
    pub accent: OverlayAccent,
    pub generation: u64,
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{
        AppKitRect, OverlayAccent, OverlayLayout, OverlayModel, ScreenRect,
        cg_rect_to_appkit_rect, compute_overlay_layout, truncate_tooltip,
    };
    use objc2::rc::Retained;
    use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{
        NSBackingStoreType, NSBezierPath, NSColor, NSFont, NSPanel, NSScreen, NSTextField, NSView,
        NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};

    const POPUP_WINDOW_LEVEL: isize = 101; // NSPopUpMenuWindowLevel

    static OVERLAY_GENERATION: AtomicU64 = AtomicU64::new(1);

    unsafe extern "C" {
        static _dispatch_main_q: c_void;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: extern "C" fn(*mut c_void),
        );
    }

    #[derive(Clone, Copy)]
    struct DrawState {
        underline: NSRect,
        pill: NSRect,
        accent: OverlayAccent,
        visible: bool,
    }

    impl Default for DrawState {
        fn default() -> Self {
            Self {
                underline: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)),
                pill: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)),
                accent: OverlayAccent::Code,
                visible: false,
            }
        }
    }

    define_class!(
        #[unsafe(super(NSView))]
        #[thread_kind = MainThreadOnly]
        #[ivars = RefCell<DrawState>]
        struct RexkitOverlayView;

        impl RexkitOverlayView {
            #[unsafe(method(drawRect:))]
            fn draw_rect(&self, _dirty_rect: NSRect) {
                let state = *self.ivars().borrow();
                if !state.visible {
                    return;
                }

                // Underline bar with rounded caps (dashed for missing local paths)
                let accent = accent_color(state.accent);
                accent.setFill();
                if state.accent == OverlayAccent::Missing {
                    let dash_w: f64 = 5.0;
                    let gap_w: f64 = 3.0;
                    let end_x = state.underline.origin.x + state.underline.size.width;
                    let mut x = state.underline.origin.x;
                    while x < end_x {
                        let seg_w = dash_w.min(end_x - x);
                        if seg_w >= 1.0 {
                            let seg = NSRect::new(
                                NSPoint::new(x, state.underline.origin.y),
                                NSSize::new(seg_w, state.underline.size.height),
                            );
                            let seg_path =
                                NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                                    seg, 1.0, 1.0,
                                );
                            seg_path.fill();
                        }
                        x += dash_w + gap_w;
                    }
                } else {
                    let underline_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                        state.underline,
                        1.0,
                        1.0,
                    );
                    underline_path.fill();
                }

                // Dark translucent rounded pill background
                let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.12, 0.15, 0.92);
                bg.setFill();
                let pill_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                    state.pill,
                    6.0,
                    6.0,
                );
                pill_path.fill();

                // Subtle rim border (warm-tinted for missing paths)
                let border = if state.accent == OverlayAccent::Missing {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.48, 0.36, 0.45)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.16)
                };
                border.setStroke();
                pill_path.setLineWidth(1.0);
                pill_path.stroke();
            }
        }
    );

    impl RexkitOverlayView {
        fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
            let this = mtm
                .alloc::<Self>()
                .set_ivars(RefCell::new(DrawState::default()));
            unsafe { msg_send![super(this), initWithFrame: frame] }
        }

        fn update_state(&self, state: DrawState) {
            *self.ivars().borrow_mut() = state;
            self.setNeedsDisplay(true);
        }
    }

    fn accent_color(accent: OverlayAccent) -> Retained<NSColor> {
        match accent {
            OverlayAccent::Code => {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.27, 0.65, 1.0, 0.96)
            }
            OverlayAccent::Directory => {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.22, 0.80, 0.62, 0.96)
            }
            OverlayAccent::Markdown => {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.58, 0.50, 1.0, 0.96)
            }
            OverlayAccent::Mermaid => {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.98, 0.68, 0.22, 0.96)
            }
            OverlayAccent::File => {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.55, 0.72, 0.95, 0.95)
            }
            OverlayAccent::Missing => {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.48, 0.36, 0.92)
            }
        }
    }

    fn to_ns_rect(r: AppKitRect) -> NSRect {
        NSRect::new(NSPoint::new(r.x, r.y), NSSize::new(r.width, r.height))
    }

    pub struct OverlayController {
        panel: Retained<NSPanel>,
        view: Retained<RexkitOverlayView>,
        label: Retained<NSTextField>,
        visible: bool,
    }

    impl OverlayController {
        pub fn new(mtm: MainThreadMarker) -> Self {
            let init_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(100.0, 32.0));
            let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
            let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
                mtm.alloc::<NSPanel>(),
                init_rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            panel.setFloatingPanel(true);
            panel.setHidesOnDeactivate(false);
            panel.setWorksWhenModal(true);
            panel.setOpaque(false);
            panel.setBackgroundColor(Some(&NSColor::clearColor()));
            panel.setHasShadow(false);
            panel.setIgnoresMouseEvents(true);
            panel.setLevel(POPUP_WINDOW_LEVEL);
            panel.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::Transient
                    | NSWindowCollectionBehavior::IgnoresCycle,
            );

            let view = RexkitOverlayView::new(mtm, init_rect);
            let label = NSTextField::initWithFrame(mtm.alloc::<NSTextField>(), init_rect);
            label.setBezeled(false);
            label.setBordered(false);
            label.setDrawsBackground(false);
            label.setEditable(false);
            label.setSelectable(false);
            label.setUsesSingleLineMode(true);
            let text_color = NSColor::colorWithSRGBRed_green_blue_alpha(0.96, 0.97, 0.99, 0.98);
            label.setTextColor(Some(&text_color));
            let font = NSFont::systemFontOfSize(12.0);
            label.setFont(Some(&font));

            view.addSubview(&label);
            panel.setContentView(Some(&view));

            Self {
                panel,
                view,
                label,
                visible: false,
            }
        }

        pub fn show(&mut self, mtm: MainThreadMarker, model: &OverlayModel) {
            let Some(primary_h) = primary_screen_height(mtm) else {
                return;
            };
            let hit_ns = cg_rect_to_appkit_rect(model.rect, primary_h);
            let vis = containing_screen_visible_frame(mtm, hit_ns);

            let display = truncate_tooltip(&model.label, 72);
            let ns_str = NSString::from_str(&display);
            self.label.setStringValue(&ns_str);
            self.label.sizeToFit();
            let measured = self.label.frame().size;
            let text_w = measured.width.min(540.0).max(24.0);
            let text_h = measured.height.max(15.0);

            let layout: OverlayLayout = compute_overlay_layout(hit_ns, text_w, text_h, vis);
            let panel_ns = to_ns_rect(layout.panel_frame);
            self.panel.setFrame_display(panel_ns, false);

            let content_bounds = NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(layout.panel_frame.width, layout.panel_frame.height),
            );
            self.view.setFrame(content_bounds);
            self.label.setFrame(to_ns_rect(layout.text_local));
            self.view.update_state(DrawState {
                underline: to_ns_rect(layout.underline_local),
                pill: to_ns_rect(layout.pill_local),
                accent: model.accent,
                visible: true,
            });

            self.panel.orderFrontRegardless();
            self.visible = true;
        }

        pub fn hide(&mut self) {
            if !self.visible {
                return;
            }
            self.view.update_state(DrawState::default());
            self.panel.orderOut(None);
            self.visible = false;
        }
    }

    fn primary_screen_height(mtm: MainThreadMarker) -> Option<f64> {
        let screens = NSScreen::screens(mtm);
        if screens.count() == 0 {
            return None;
        }
        Some(screens.objectAtIndex(0).frame().size.height)
    }

    fn containing_screen_visible_frame(
        mtm: MainThreadMarker,
        hit_ns: AppKitRect,
    ) -> Option<AppKitRect> {
        let screens = NSScreen::screens(mtm);
        let cx = hit_ns.x + hit_ns.width * 0.5;
        let cy = hit_ns.y + hit_ns.height * 0.5;
        for i in 0..screens.count() {
            let screen = screens.objectAtIndex(i);
            let f = screen.frame();
            if cx >= f.origin.x
                && cx <= f.origin.x + f.size.width
                && cy >= f.origin.y
                && cy <= f.origin.y + f.size.height
            {
                let v = screen.visibleFrame();
                return Some(AppKitRect {
                    x: v.origin.x,
                    y: v.origin.y,
                    width: v.size.width,
                    height: v.size.height,
                });
            }
        }
        if screens.count() > 0 {
            let v = screens.objectAtIndex(0).visibleFrame();
            Some(AppKitRect {
                x: v.origin.x,
                y: v.origin.y,
                width: v.size.width,
                height: v.size.height,
            })
        } else {
            None
        }
    }

    thread_local! {
        static MAIN_OVERLAY: RefCell<Option<OverlayController>> = const { RefCell::new(None) };
    }

    enum OverlayCommand {
        Show(OverlayModel),
        Hide,
    }

    /// Initialize the main-thread overlay panel. Must be called on the main thread.
    pub fn init_main_overlay(mtm: MainThreadMarker) {
        MAIN_OVERLAY.with(|slot| {
            let mut guard = slot.borrow_mut();
            if guard.is_none() {
                *guard = Some(OverlayController::new(mtm));
            }
        });
    }

    pub fn current_generation() -> u64 {
        OVERLAY_GENERATION.load(Ordering::SeqCst)
    }

    pub fn bump_generation() -> u64 {
        OVERLAY_GENERATION.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn apply_command_on_main(mtm: MainThreadMarker, cmd: OverlayCommand) {
        MAIN_OVERLAY.with(|slot| {
            let mut guard = slot.borrow_mut();
            let ctrl = guard.get_or_insert_with(|| OverlayController::new(mtm));
            match cmd {
                OverlayCommand::Show(model) => {
                    if model.generation == current_generation() {
                        ctrl.show(mtm, &model);
                    }
                }
                OverlayCommand::Hide => {
                    ctrl.hide();
                }
            }
        });
    }

    extern "C" fn dispatch_trampoline(ctx: *mut c_void) {
        let cmd = unsafe { Box::from_raw(ctx.cast::<OverlayCommand>()) };
        if let Some(mtm) = MainThreadMarker::new() {
            apply_command_on_main(mtm, *cmd);
        }
    }

    /// Show or update the overlay panel. Safe to call from any thread.
    pub fn dispatch_overlay_show(model: OverlayModel) {
        if let Some(mtm) = MainThreadMarker::new() {
            apply_command_on_main(mtm, OverlayCommand::Show(model));
        } else {
            let boxed = Box::new(OverlayCommand::Show(model));
            let ptr = Box::into_raw(boxed).cast::<c_void>();
            unsafe {
                dispatch_async_f(
                    std::ptr::addr_of!(_dispatch_main_q),
                    ptr,
                    dispatch_trampoline,
                );
            }
        }
    }

    /// Immediately hide the overlay panel and invalidate any in-flight hover results.
    pub fn dispatch_overlay_hide() {
        bump_generation();
        if let Some(mtm) = MainThreadMarker::new() {
            apply_command_on_main(mtm, OverlayCommand::Hide);
        } else {
            let boxed = Box::new(OverlayCommand::Hide);
            let ptr = Box::into_raw(boxed).cast::<c_void>();
            unsafe {
                dispatch_async_f(
                    std::ptr::addr_of!(_dispatch_main_q),
                    ptr,
                    dispatch_trampoline,
                );
            }
        }
    }

    pub fn screen_rect_from_cg(r: core_graphics::geometry::CGRect) -> ScreenRect {
        ScreenRect::new(r.origin.x, r.origin.y, r.size.width, r.size.height)
    }
}

#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cg_to_appkit_primary_screen() {
        let cg = ScreenRect::new(313.0, 150.0, 85.0, 18.5);
        let ns = cg_rect_to_appkit_rect(cg, 1329.0);
        assert_eq!(ns.x, 313.0);
        assert!((ns.y - 1160.5).abs() < 1e-6);
        assert_eq!(ns.width, 85.0);
        assert_eq!(ns.height, 18.5);
    }

    #[test]
    fn cg_to_appkit_negative_x_secondary_monitor() {
        // Multi-monitor layout where secondary display lies to the left of primary.
        let cg = ScreenRect::new(-189.0, 39.0, 120.0, 20.0);
        let ns = cg_rect_to_appkit_rect(cg, 1080.0);
        assert_eq!(ns.x, -189.0);
        assert!((ns.y - 1021.0).abs() < 1e-6);
    }

    #[test]
    fn cg_to_appkit_negative_y_upper_monitor() {
        // Secondary display positioned above primary display.
        let cg = ScreenRect::new(100.0, -500.0, 90.0, 18.0);
        let ns = cg_rect_to_appkit_rect(cg, 1080.0);
        assert_eq!(ns.x, 100.0);
        assert!((ns.y - 1562.0).abs() < 1e-6);
    }

    #[test]
    fn overlay_layout_flips_above_when_near_bottom_edge() {
        let vis = AppKitRect {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
        };
        let hit_near_bottom = AppKitRect {
            x: 200.0,
            y: 12.0,
            width: 120.0,
            height: 18.0,
        };
        let layout = compute_overlay_layout(hit_near_bottom, 180.0, 16.0, Some(vis));
        // Pill should be flipped above the underline inside the panel.
        assert!(layout.pill_local.y > layout.underline_local.y);
    }

    #[test]
    fn overlay_layout_clamps_horizontally_on_right_edge() {
        let vis = AppKitRect {
            x: -1920.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let hit_near_right = AppKitRect {
            x: -60.0,
            y: 500.0,
            width: 50.0,
            height: 18.0,
        };
        let layout = compute_overlay_layout(hit_near_right, 260.0, 16.0, Some(vis));
        let pill_right = layout.panel_frame.x + layout.pill_local.x + layout.pill_local.width;
        assert!(pill_right <= vis.x + vis.width - MARGIN + 0.01);
    }

    #[test]
    fn truncate_tooltip_preserves_short_and_middle_truncates_long() {
        assert_eq!(truncate_tooltip("short.rs", 20), "short.rs");
        let long = "~/Code/workspace/very/deeply/nested/project/src/module/file.rs:142 [Cursor]";
        let t = truncate_tooltip(long, 32);
        assert!(t.chars().count() <= 32);
        assert!(t.contains('…'));
        assert!(t.ends_with("[Cursor]"));
    }

    #[test]
    fn overlay_layout_allows_1350px_wide_underline_without_960px_truncation() {
        let vis = AppKitRect {
            x: 0.0,
            y: 0.0,
            width: 2056.0,
            height: 1290.0,
        };
        let wide_hit = AppKitRect {
            x: 120.0,
            y: 600.0,
            width: 1350.0,
            height: 18.5,
        };
        let layout = compute_overlay_layout(wide_hit, 360.0, 16.0, Some(vis));
        assert!((layout.underline_local.width - 1350.0).abs() < 1e-6);
        assert!(layout.panel_frame.width >= 1350.0);
        // Pill remains compact and within screen bounds.
        assert!(layout.pill_local.width <= 560.0);
        let pill_right = layout.panel_frame.x + layout.pill_local.x + layout.pill_local.width;
        assert!(pill_right <= vis.x + vis.width - MARGIN + 0.01);
    }
}
