use crate::companion::overlay::ScreenRect;

fn same_visual_line(a: &ScreenRect, b: &ScreenRect) -> bool {
    let tol = (a.height.max(b.height) * 0.5).max(4.0);
    (a.y - b.y).abs() <= tol
}

fn union_same_line(a: ScreenRect, b: ScreenRect, min_height: f64) -> ScreenRect {
    let min_x = a.x.min(b.x);
    let max_x = (a.x + a.width).max(b.x + b.width);
    let min_y = a.y.min(b.y);
    let max_y = (a.y + a.height).max(b.y + b.height);
    ScreenRect::new(
        min_x,
        min_y,
        (max_x - min_x).max(1.0),
        (max_y - min_y).max(min_height),
    )
}

fn is_wrap_indent_unit(u: u16) -> bool {
    u == b' ' as u16 || u == b'\t' as u16 || u == b'>' as u16 || u == 0x2502 /* '│' */
}

fn is_trailing_pad_unit(u: u16) -> bool {
    u == b' ' as u16 || u == b'\t' as u16 || u == b'\r' as u16
}

/// Resolve the bounding rect of the visual line containing `cursor_idx` within the UTF-16 span
/// `[span_start, span_start + span_len)`.
///
/// Works reliably even when `AXBoundsForRange` on a multi-line range only returns the first line's
/// rect (as observed in `Rex.app`) or when a single visual line spans 100+ characters.
pub fn resolve_visual_line_span_rect<F>(
    span_start: usize,
    span_len: usize,
    cursor_idx: usize,
    char_bounds: F,
) -> Option<ScreenRect>
where
    F: FnMut(usize) -> Option<ScreenRect>,
{
    resolve_visual_line_span_rect_with_text(span_start, span_len, cursor_idx, None, char_bounds)
}

/// Same as [`resolve_visual_line_span_rect`], with optional `text_window` (`(window_start_utf16,
/// text)`) to trim physical-wrap leading indent / trailing padding spaces from the underlined
/// segment on wrapped lines.
pub fn resolve_visual_line_span_rect_with_text<F>(
    span_start: usize,
    span_len: usize,
    cursor_idx: usize,
    text_window: Option<(usize, &str)>,
    mut char_bounds: F,
) -> Option<ScreenRect>
where
    F: FnMut(usize) -> Option<ScreenRect>,
{
    if span_len == 0 {
        return None;
    }
    let last_idx = span_start.saturating_add(span_len - 1);
    let clamped_cursor = cursor_idx.clamp(span_start, last_idx);

    // 1. Locate a valid anchor character rect at (or immediately adjacent to) the cursor.
    let anchor_candidates = [
        clamped_cursor,
        clamped_cursor.saturating_sub(1).max(span_start),
        (clamped_cursor + 1).min(last_idx),
        span_start,
        last_idx,
    ];
    let mut anchor: Option<(usize, ScreenRect)> = None;
    for idx in anchor_candidates {
        if let Some(r) = char_bounds(idx) {
            anchor = Some((idx, r));
            break;
        }
    }
    let (anchor_idx, anchor_rect) = anchor?;

    if span_start == last_idx {
        return Some(anchor_rect);
    }

    // 2. Fast path: check both endpoints directly (3 AX calls total for any single-line span).
    let start_probe = if span_start == anchor_idx {
        Some((span_start, anchor_rect))
    } else {
        char_bounds(span_start).map(|r| (span_start, r))
    };
    let end_probe = if last_idx == anchor_idx {
        Some((last_idx, anchor_rect))
    } else {
        char_bounds(last_idx)
            .map(|r| (last_idx, r))
            .or_else(|| {
                // Handle UTF-16 trailing low surrogate whose bounds live on the high surrogate.
                if last_idx > span_start {
                    char_bounds(last_idx - 1).map(|r| (last_idx - 1, r))
                } else {
                    None
                }
            })
    };

    let start_same = start_probe
        .as_ref()
        .is_some_and(|(_, r)| same_visual_line(&anchor_rect, r));
    let end_same = end_probe
        .as_ref()
        .is_some_and(|(_, r)| same_visual_line(&anchor_rect, r));

    if start_same && end_same {
        let (_, sr) = start_probe.unwrap();
        let (_, er) = end_probe.unwrap();
        let u = union_same_line(sr, er, anchor_rect.height);
        return Some(union_same_line(u, anchor_rect, anchor_rect.height));
    }

    // 3. Multi-line span: binary-search left boundary on the cursor's visual line.
    let (mut best_left, mut best_left_rect) = if start_same {
        start_probe.unwrap()
    } else {
        let mut bl = anchor_idx;
        let mut bl_rect = anchor_rect;
        let mut lo = span_start.saturating_add(1);
        let mut hi = anchor_idx;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let probed = char_bounds(mid).map(|r| (mid, r)).or_else(|| {
                if mid > lo {
                    char_bounds(mid - 1).map(|r| (mid - 1, r))
                } else {
                    None
                }
            });
            if let Some((p_idx, p_rect)) = probed {
                if same_visual_line(&anchor_rect, &p_rect) {
                    if p_idx < bl {
                        bl = p_idx;
                        bl_rect = p_rect;
                    }
                    hi = p_idx;
                    continue;
                }
            }
            lo = mid + 1;
        }
        (bl, bl_rect)
    };

    // 4. Multi-line span: binary-search right boundary on the cursor's visual line.
    let (best_right, mut best_right_rect) = if end_same {
        end_probe.unwrap()
    } else {
        let mut br = anchor_idx;
        let mut br_rect = anchor_rect;
        let mut lo = anchor_idx.saturating_add(1);
        let mut hi = last_idx;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let probed = char_bounds(mid).map(|r| (mid, r)).or_else(|| {
                if mid < hi {
                    char_bounds(mid + 1).map(|r| (mid + 1, r))
                } else {
                    None
                }
            });
            if let Some((p_idx, p_rect)) = probed {
                if same_visual_line(&anchor_rect, &p_rect) {
                    if p_idx > br {
                        br = p_idx;
                        br_rect = p_rect;
                    }
                    lo = p_idx.saturating_add(1);
                    continue;
                }
            }
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
        (br, br_rect)
    };

    // 5. Optional cleanup for physical-wrap indent/padding when text_window is available.
    if let Some((win_start, text)) = text_window {
        if best_left > span_start || best_right < last_idx {
            let units: Vec<u16> = text.encode_utf16().collect();
            if best_left > span_start && best_left >= win_start {
                let rel = best_left - win_start;
                if rel > 0 && rel < units.len() && units[rel - 1] == b'\n' as u16 {
                    let mut idx = best_left;
                    while idx < anchor_idx {
                        let r_idx = idx - win_start;
                        if r_idx < units.len() && is_wrap_indent_unit(units[r_idx]) {
                            idx += 1;
                        } else {
                            break;
                        }
                    }
                    if idx != best_left {
                        if let Some(r) = char_bounds(idx) {
                            if same_visual_line(&anchor_rect, &r) {
                                best_left = idx;
                                best_left_rect = r;
                            }
                        }
                    }
                }
            }
            if best_right < last_idx && best_right >= win_start {
                let rel = best_right - win_start;
                let before_newline = rel + 1 < units.len()
                    && (units[rel + 1] == b'\n' as u16 || units[rel + 1] == b'\r' as u16);
                if before_newline {
                    let mut idx = best_right;
                    while idx > anchor_idx {
                        let r_idx = idx - win_start;
                        if r_idx < units.len() && is_trailing_pad_unit(units[r_idx]) {
                            idx -= 1;
                        } else {
                            break;
                        }
                    }
                    if idx != best_right {
                        if let Some(r) = char_bounds(idx) {
                            if same_visual_line(&anchor_rect, &r) {
                                best_right_rect = r;
                            }
                        }
                    }
                }
            }
        }
    }

    let _ = best_left;
    let combined = union_same_line(best_left_rect, best_right_rect, anchor_rect.height);
    Some(union_same_line(combined, anchor_rect, anchor_rect.height))
}

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::Result;
    use core_foundation::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
    use core_foundation::base::{CFGetTypeID, CFRelease, CFRetain, CFTypeID, CFTypeRef, TCFType};
    use core_foundation::base::{CFIndex, CFRange};
    use core_foundation::number::CFNumber;
    use core_foundation::string::{CFString, CFStringRef};
    use core_graphics::geometry::{CGPoint, CGRect, CGSize};
    use objc2_app_kit::{NSRunningApplication, NSWorkspace};
    use objc2_foundation::NSString;
    use serde_json::{Value, json};
    use std::ffi::c_void;
    use std::ptr;

    pub const REX_BUNDLE_ID: &str = "com.superlogical.rex";

    type AXError = i32;
    type AXValueType = u32;
    type AXUIElementRef = *const c_void;
    type AXValueRef = *const c_void;

    const K_AX_ERROR_SUCCESS: AXError = 0;
    const K_AX_VALUE_TYPE_CG_POINT: AXValueType = 1;
    const K_AX_VALUE_TYPE_CG_SIZE: AXValueType = 2;
    const K_AX_VALUE_TYPE_CG_RECT: AXValueType = 3;
    const K_AX_VALUE_TYPE_CF_RANGE: AXValueType = 4;

    const AX_IPC_TIMEOUT_SECS: f32 = 0.15;
    const MAX_TEXT_WINDOW_UTF16: isize = 16_384;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
        fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32)
        -> AXError;
        fn AXUIElementCopyElementAtPosition(
            application: AXUIElementRef,
            x: f32,
            y: f32,
            element: *mut AXUIElementRef,
        ) -> AXError;
        fn AXUIElementCopyAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> AXError;
        fn AXUIElementCopyParameterizedAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            parameter: CFTypeRef,
            result: *mut CFTypeRef,
        ) -> AXError;
        fn AXValueCreate(the_type: AXValueType, value_ptr: *const c_void) -> AXValueRef;
        fn AXValueGetValue(
            value: AXValueRef,
            the_type: AXValueType,
            value_ptr: *mut c_void,
        ) -> u8;
        fn AXValueGetTypeID() -> CFTypeID;
        fn AXUIElementGetTypeID() -> CFTypeID;
    }

    /// Owned wrapper around a macOS `AXUIElementRef`.
    #[derive(Debug)]
    pub struct AxElement {
        raw: AXUIElementRef,
    }

    // SAFETY: macOS Accessibility CF objects (`AXUIElementRef`) are reference-counted
    // CoreFoundation objects safe to transfer and query across threads.
    unsafe impl Send for AxElement {}
    unsafe impl Sync for AxElement {}

    impl Clone for AxElement {
        fn clone(&self) -> Self {
            unsafe {
                CFRetain(self.raw);
            }
            Self { raw: self.raw }
        }
    }

    impl Drop for AxElement {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe {
                    CFRelease(self.raw);
                }
            }
        }
    }

    impl AxElement {
        fn from_owned(raw: AXUIElementRef) -> Option<Self> {
            if raw.is_null() {
                None
            } else {
                Some(Self { raw })
            }
        }

        fn from_borrowed(raw: AXUIElementRef) -> Option<Self> {
            if raw.is_null() {
                None
            } else {
                unsafe {
                    CFRetain(raw);
                }
                Some(Self { raw })
            }
        }

        pub fn application(pid: i32) -> Option<Self> {
            let raw = unsafe { AXUIElementCreateApplication(pid) };
            let el = Self::from_owned(raw)?;
            el.set_timeout(AX_IPC_TIMEOUT_SECS);
            Some(el)
        }

        pub fn set_timeout(&self, secs: f32) {
            unsafe {
                AXUIElementSetMessagingTimeout(self.raw, secs);
            }
        }

        pub fn element_at_position(&self, x: f32, y: f32) -> Option<Self> {
            let mut out: AXUIElementRef = ptr::null();
            let err = unsafe { AXUIElementCopyElementAtPosition(self.raw, x, y, &mut out) };
            if err == K_AX_ERROR_SUCCESS {
                let el = Self::from_owned(out)?;
                el.set_timeout(AX_IPC_TIMEOUT_SECS);
                Some(el)
            } else {
                None
            }
        }

        fn copy_attr_raw(&self, attr: &str) -> Option<CFTypeRef> {
            let key = CFString::new(attr);
            let mut val: CFTypeRef = ptr::null();
            let err = unsafe {
                AXUIElementCopyAttributeValue(self.raw, key.as_concrete_TypeRef(), &mut val)
            };
            if err == K_AX_ERROR_SUCCESS && !val.is_null() {
                Some(val)
            } else {
                None
            }
        }

        fn copy_param_attr_raw(&self, attr: &str, param: CFTypeRef) -> Option<CFTypeRef> {
            let key = CFString::new(attr);
            let mut val: CFTypeRef = ptr::null();
            let err = unsafe {
                AXUIElementCopyParameterizedAttributeValue(
                    self.raw,
                    key.as_concrete_TypeRef(),
                    param,
                    &mut val,
                )
            };
            if err == K_AX_ERROR_SUCCESS && !val.is_null() {
                Some(val)
            } else {
                None
            }
        }

        pub fn attr_string(&self, attr: &str) -> Option<String> {
            let raw = self.copy_attr_raw(attr)?;
            let tid = unsafe { CFGetTypeID(raw) };
            if tid == CFString::type_id() {
                let cf = unsafe { CFString::wrap_under_create_rule(raw as CFStringRef) };
                Some(cf.to_string())
            } else {
                unsafe { CFRelease(raw) };
                None
            }
        }

        pub fn attr_i64(&self, attr: &str) -> Option<i64> {
            let raw = self.copy_attr_raw(attr)?;
            let tid = unsafe { CFGetTypeID(raw) };
            if tid == CFNumber::type_id() {
                let num = unsafe { CFNumber::wrap_under_create_rule(raw as _) };
                num.to_i64()
            } else {
                unsafe { CFRelease(raw) };
                None
            }
        }

        pub fn attr_element(&self, attr: &str) -> Option<Self> {
            let raw = self.copy_attr_raw(attr)?;
            let tid = unsafe { CFGetTypeID(raw) };
            let ax_tid = unsafe { AXUIElementGetTypeID() };
            if tid == ax_tid {
                let el = Self::from_owned(raw)?;
                el.set_timeout(AX_IPC_TIMEOUT_SECS);
                Some(el)
            } else {
                unsafe { CFRelease(raw) };
                None
            }
        }

        pub fn attr_elements(&self, attr: &str) -> Vec<Self> {
            let Some(raw) = self.copy_attr_raw(attr) else {
                return Vec::new();
            };
            let tid = unsafe { CFGetTypeID(raw) };
            let arr_tid = unsafe { core_foundation::array::CFArrayGetTypeID() };
            if tid != arr_tid {
                unsafe { CFRelease(raw) };
                return Vec::new();
            }
            let arr = raw as CFArrayRef;
            let count = unsafe { CFArrayGetCount(arr) };
            let ax_tid = unsafe { AXUIElementGetTypeID() };
            let mut out = Vec::with_capacity(count.max(0) as usize);
            for i in 0..count {
                let item = unsafe { CFArrayGetValueAtIndex(arr, i) };
                if !item.is_null() && unsafe { CFGetTypeID(item) } == ax_tid {
                    if let Some(el) = Self::from_borrowed(item) {
                        el.set_timeout(AX_IPC_TIMEOUT_SECS);
                        out.push(el);
                    }
                }
            }
            unsafe { CFRelease(raw) };
            out
        }

        pub fn attr_point(&self, attr: &str) -> Option<CGPoint> {
            let raw = self.copy_attr_raw(attr)?;
            extract_ax_point(raw)
        }

        pub fn attr_size(&self, attr: &str) -> Option<CGSize> {
            let raw = self.copy_attr_raw(attr)?;
            extract_ax_size(raw)
        }

        pub fn attr_rect(&self, attr: &str) -> Option<CGRect> {
            let raw = self.copy_attr_raw(attr)?;
            extract_ax_rect(raw)
        }

        pub fn frame(&self) -> Option<CGRect> {
            if let Some(rect) = self.attr_rect("AXFrame") {
                return Some(rect);
            }
            let origin = self.attr_point("AXPosition")?;
            let size = self.attr_size("AXSize")?;
            Some(CGRect::new(&origin, &size))
        }

        pub fn range_for_position(&self, point: CGPoint) -> Option<CFRange> {
            let ax_val =
                unsafe { AXValueCreate(K_AX_VALUE_TYPE_CG_POINT, (&point as *const CGPoint).cast()) };
            if ax_val.is_null() {
                return None;
            }
            let raw = self.copy_param_attr_raw("AXRangeForPosition", ax_val);
            unsafe { CFRelease(ax_val) };
            extract_ax_range(raw?)
        }

        pub fn line_for_index(&self, index: CFIndex) -> Option<i64> {
            let num = CFNumber::from(index as i64);
            let raw = self.copy_param_attr_raw("AXLineForIndex", num.as_CFTypeRef())?;
            let tid = unsafe { CFGetTypeID(raw) };
            if tid == CFNumber::type_id() {
                let out = unsafe { CFNumber::wrap_under_create_rule(raw as _) };
                out.to_i64()
            } else {
                unsafe { CFRelease(raw) };
                None
            }
        }

        pub fn range_for_line(&self, line: i64) -> Option<CFRange> {
            if line < 0 {
                return None;
            }
            let num = CFNumber::from(line);
            let raw = self.copy_param_attr_raw("AXRangeForLine", num.as_CFTypeRef())?;
            extract_ax_range(raw)
        }

        pub fn string_for_range(&self, range: CFRange) -> Option<String> {
            if range.location < 0 || range.length < 0 {
                return None;
            }
            let ax_val =
                unsafe { AXValueCreate(K_AX_VALUE_TYPE_CF_RANGE, (&range as *const CFRange).cast()) };
            if ax_val.is_null() {
                return None;
            }
            let raw = self.copy_param_attr_raw("AXStringForRange", ax_val);
            unsafe { CFRelease(ax_val) };
            let raw = raw?;
            let tid = unsafe { CFGetTypeID(raw) };
            if tid == CFString::type_id() {
                let s = unsafe { CFString::wrap_under_create_rule(raw as CFStringRef) };
                Some(s.to_string())
            } else {
                unsafe { CFRelease(raw) };
                None
            }
        }

        pub fn bounds_for_range(&self, range: CFRange) -> Option<CGRect> {
            if range.location < 0 || range.length <= 0 {
                return None;
            }
            let ax_val =
                unsafe { AXValueCreate(K_AX_VALUE_TYPE_CF_RANGE, (&range as *const CFRange).cast()) };
            if ax_val.is_null() {
                return None;
            }
            let raw = self.copy_param_attr_raw("AXBoundsForRange", ax_val);
            unsafe { CFRelease(ax_val) };
            let rect = extract_ax_rect(raw?)?;
            if rect.origin.x.is_finite()
                && rect.origin.y.is_finite()
                && rect.size.width.is_finite()
                && rect.size.height.is_finite()
                && rect.size.width > 0.0
                && rect.size.height > 0.0
            {
                Some(rect)
            } else {
                None
            }
        }
    }

    fn extract_ax_point(raw: CFTypeRef) -> Option<CGPoint> {
        let ok = unsafe { CFGetTypeID(raw) == AXValueGetTypeID() };
        let mut out = CGPoint::new(0.0, 0.0);
        let decoded = ok
            && unsafe {
                AXValueGetValue(raw, K_AX_VALUE_TYPE_CG_POINT, (&mut out as *mut CGPoint).cast())
                    != 0
            };
        unsafe { CFRelease(raw) };
        if decoded { Some(out) } else { None }
    }

    fn extract_ax_size(raw: CFTypeRef) -> Option<CGSize> {
        let ok = unsafe { CFGetTypeID(raw) == AXValueGetTypeID() };
        let mut out = CGSize::new(0.0, 0.0);
        let decoded = ok
            && unsafe {
                AXValueGetValue(raw, K_AX_VALUE_TYPE_CG_SIZE, (&mut out as *mut CGSize).cast()) != 0
            };
        unsafe { CFRelease(raw) };
        if decoded { Some(out) } else { None }
    }

    fn extract_ax_rect(raw: CFTypeRef) -> Option<CGRect> {
        let ok = unsafe { CFGetTypeID(raw) == AXValueGetTypeID() };
        let mut out = CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(0.0, 0.0));
        let decoded = ok
            && unsafe {
                AXValueGetValue(raw, K_AX_VALUE_TYPE_CG_RECT, (&mut out as *mut CGRect).cast()) != 0
            };
        unsafe { CFRelease(raw) };
        if decoded { Some(out) } else { None }
    }

    fn extract_ax_range(raw: CFTypeRef) -> Option<CFRange> {
        let ok = unsafe { CFGetTypeID(raw) == AXValueGetTypeID() };
        let mut out = CFRange {
            location: 0,
            length: 0,
        };
        let decoded = ok
            && unsafe {
                AXValueGetValue(raw, K_AX_VALUE_TYPE_CF_RANGE, (&mut out as *mut CFRange).cast())
                    != 0
            };
        unsafe { CFRelease(raw) };
        if decoded { Some(out) } else { None }
    }

    pub fn is_process_trusted() -> bool {
        unsafe { AXIsProcessTrusted() != 0 }
    }

    pub fn frontmost_app_info() -> Option<(String, i32)> {
        let ws = NSWorkspace::sharedWorkspace();
        let app = ws.frontmostApplication()?;
        let bundle = app.bundleIdentifier()?.to_string();
        let pid = app.processIdentifier();
        Some((bundle, pid))
    }

    pub fn is_rex_frontmost() -> Option<i32> {
        let (bundle, pid) = frontmost_app_info()?;
        if bundle == REX_BUNDLE_ID && pid > 0 {
            Some(pid)
        } else {
            None
        }
    }

    pub fn find_rex_pids() -> Vec<i32> {
        let bid = NSString::from_str(REX_BUNDLE_ID);
        let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&bid);
        let mut pids = Vec::new();
        for i in 0..apps.count() {
            let app = apps.objectAtIndex(i);
            let pid = app.processIdentifier();
            if pid > 0 {
                pids.push(pid);
            }
        }
        pids
    }

    #[derive(Debug, Clone)]
    pub struct AxTerminalHit {
        pub ax_element: AxElement,
        pub block_label: Option<String>,
        pub window_title: Option<String>,
        pub text_window: String,
        pub window_start_utf16: usize,
        pub cursor_utf16: usize,
        pub cursor_global_utf16: usize,
        pub line_index: i64,
        pub text_area_frame: CGRect,
    }

    impl AxTerminalHit {
        /// Map a relative `(start, len)` UTF-16 span inside `self.text_window` back to
        /// screen coordinates via `AXBoundsForRange`.
        ///
        /// Always resolves the exact visual line containing `self.cursor_global_utf16` so that:
        /// - Single-line long paths (100+ chars / >1000px) get full start-to-end bounds with no
        ///   character truncation.
        /// - Multi-line wrapped paths (soft-wrapped or physically wrapped) highlight the exact
        ///   visual line currently under the cursor, even when `AXBoundsForRange` on a multi-line
        ///   range only reports the first line's rect.
        pub fn bounds_for_relative_span(&self, span_utf16: (usize, usize)) -> Option<CGRect> {
            let (rel_start, rel_len) = span_utf16;
            let global_start = self.window_start_utf16 + rel_start;
            let global_len = rel_len.max(1);

            if let Some(sr) = super::resolve_visual_line_span_rect_with_text(
                global_start,
                global_len,
                self.cursor_global_utf16,
                Some((self.window_start_utf16, self.text_window.as_str())),
                |idx| {
                    self.ax_element
                        .bounds_for_range(CFRange {
                            location: idx as CFIndex,
                            length: 1,
                        })
                        .map(|r| {
                            crate::companion::overlay::ScreenRect::new(
                                r.origin.x,
                                r.origin.y,
                                r.size.width,
                                r.size.height,
                            )
                        })
                },
            ) {
                return Some(CGRect::new(
                    &CGPoint::new(sr.x, sr.y),
                    &CGSize::new(sr.width, sr.height),
                ));
            }

            let global_loc = global_start as CFIndex;
            let global_range = CFRange {
                location: global_loc,
                length: global_len as CFIndex,
            };

            if let Some(rect) = self.ax_element.bounds_for_range(global_range) {
                if rect.size.height <= 64.0 {
                    return Some(rect);
                }
            }

            // Fallback: clamp to the hovered line's range intersecting the span (no 80-char cap).
            if let Some(line_range) = self.ax_element.range_for_line(self.line_index) {
                let line_start = line_range.location;
                let line_end = line_range.location + line_range.length;
                let span_end = global_loc + global_len as CFIndex;
                let clamped_start = global_loc.max(line_start).min(line_end.saturating_sub(1));
                let clamped_end = span_end.min(line_end).max(clamped_start + 1);
                let full_len = (clamped_end - clamped_start).max(1);
                if let Some(rect) = self.ax_element.bounds_for_range(CFRange {
                    location: clamped_start,
                    length: full_len,
                }) {
                    return Some(rect);
                }
            }

            // Last-resort single character at cursor.
            self.ax_element.bounds_for_range(CFRange {
                location: self.cursor_global_utf16 as CFIndex,
                length: 1,
            })
        }
    }

    /// Hit-test `point` (macOS CG top-left screen coordinates) against the frontmost Rex window.
    ///
    /// `context_lines` specifies how many lines before and after the cursor line to include
    /// (e.g. `2` for a 5-line window around wrapped paths, or `24` when Mermaid detection is active).
    pub fn hit_test_rex(point: CGPoint, context_lines: i64) -> Option<AxTerminalHit> {
        if !is_process_trusted() {
            return None;
        }
        let pid = is_rex_frontmost()?;
        hit_test_rex_pid(pid, point, context_lines)
    }

    pub fn hit_test_rex_pid(
        pid: i32,
        point: CGPoint,
        context_lines: i64,
    ) -> Option<AxTerminalHit> {
        let app = AxElement::application(pid)?;
        let text_area = find_text_area_at_point(&app, point)?;
        let text_area_frame = text_area.frame()?;
        if !rect_contains_point(&text_area_frame, point) {
            return None;
        }

        let block_label = extract_block_label(&text_area);
        let window_title = extract_window_title(&text_area);

        let cursor_range = text_area.range_for_position(point)?;
        if cursor_range.location < 0 {
            return None;
        }
        let line_index = text_area.line_for_index(cursor_range.location)?;

        let radius = context_lines.max(2);
        let start_line = (line_index - radius).max(0);
        let start_range = text_area
            .range_for_line(start_line)
            .or_else(|| text_area.range_for_line(line_index))?;

        let end_offset = find_window_end_offset(&text_area, line_index, radius, cursor_range.location)?;

        let mut win_start = start_range.location.min(cursor_range.location);
        let mut win_end = end_offset.max(cursor_range.location + cursor_range.length.max(1));

        // Guard against pathologically huge single lines (e.g., minified JSON dumps).
        if win_end - win_start > MAX_TEXT_WINDOW_UTF16 {
            let half = MAX_TEXT_WINDOW_UTF16 / 2;
            win_start = (cursor_range.location - half).max(win_start);
            win_end = (win_start + MAX_TEXT_WINDOW_UTF16).min(win_end);
        }

        let combined = CFRange {
            location: win_start,
            length: (win_end - win_start).max(1),
        };
        let text_window = text_area.string_for_range(combined)?;
        let utf16_len = text_window.encode_utf16().count();
        let cursor_utf16 = ((cursor_range.location - win_start).max(0) as usize).min(utf16_len);

        Some(AxTerminalHit {
            ax_element: text_area,
            block_label,
            window_title,
            text_window,
            window_start_utf16: win_start as usize,
            cursor_utf16,
            cursor_global_utf16: cursor_range.location as usize,
            line_index,
            text_area_frame,
        })
    }

    fn find_window_end_offset(
        text_area: &AxElement,
        line_index: i64,
        radius: i64,
        cursor_loc: CFIndex,
    ) -> Option<CFIndex> {
        let target_end_line = line_index + radius;
        if let Some(r) = text_area.range_for_line(target_end_line) {
            return Some(r.location + r.length);
        }
        // Binary search between `line_index` and `target_end_line` to find the last valid line.
        let mut lo = line_index;
        let mut hi = target_end_line;
        let mut best = text_area
            .range_for_line(line_index)
            .map(|r| r.location + r.length)
            .unwrap_or(cursor_loc + 1);
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if let Some(r) = text_area.range_for_line(mid) {
                best = r.location + r.length;
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Some(best)
    }

    fn find_text_area_at_point(app: &AxElement, point: CGPoint) -> Option<AxElement> {
        // Fast path: AXUIElementCopyElementAtPosition (on Rex this typically returns the child
        // AXScrollArea inside AXTextArea, so walk up AXParent to reach AXTextArea).
        if let Some(hit) = app.element_at_position(point.x as f32, point.y as f32) {
            if let Some(ta) = ascend_to_role(&hit, "AXTextArea", 8) {
                return Some(ta);
            }
        }

        // Fallback: traverse AXWindows and locate the AXTextArea whose frame contains `point`.
        for win in app.attr_elements("AXWindows") {
            if let Some(frame) = win.frame() {
                if !rect_contains_point(&frame, point) {
                    continue;
                }
            }
            if let Some(ta) = find_text_area_in_tree(&win, point, 0, 10) {
                return Some(ta);
            }
        }
        None
    }

    fn ascend_to_role(start: &AxElement, target_role: &str, max_hops: usize) -> Option<AxElement> {
        let mut cur = start.clone();
        for _ in 0..=max_hops {
            if cur.attr_string("AXRole").as_deref() == Some(target_role) {
                return Some(cur);
            }
            cur = cur.attr_element("AXParent")?;
        }
        None
    }

    fn find_text_area_in_tree(
        node: &AxElement,
        point: CGPoint,
        depth: usize,
        max_depth: usize,
    ) -> Option<AxElement> {
        if depth > max_depth {
            return None;
        }
        if node.attr_string("AXRole").as_deref() == Some("AXTextArea") {
            if let Some(frame) = node.frame() {
                if rect_contains_point(&frame, point) {
                    return Some(node.clone());
                }
            }
            return None;
        }
        for child in node.attr_elements("AXChildren") {
            if let Some(found) = find_text_area_in_tree(&child, point, depth + 1, max_depth) {
                return Some(found);
            }
        }
        None
    }

    fn collect_text_areas(node: &AxElement, depth: usize, max_depth: usize, out: &mut Vec<AxElement>) {
        if depth > max_depth {
            return;
        }
        if node.attr_string("AXRole").as_deref() == Some("AXTextArea") {
            out.push(node.clone());
            return;
        }
        for child in node.attr_elements("AXChildren") {
            collect_text_areas(&child, depth + 1, max_depth, out);
        }
    }

    fn extract_block_label(text_area: &AxElement) -> Option<String> {
        let mut cur = text_area.attr_element("AXParent")?;
        for _ in 0..4 {
            let role = cur.attr_string("AXRole");
            let desc = cur.attr_string("AXDescription");
            if role.as_deref() == Some("AXGroup") {
                if let Some(d) = desc {
                    let trimmed = d.trim();
                    if !trimmed.is_empty()
                        && trimmed != "Terminal"
                        && trimmed != "Split layout"
                    {
                        return Some(trimmed.to_string());
                    }
                }
            }
            match cur.attr_element("AXParent") {
                Some(parent) => cur = parent,
                None => break,
            }
        }
        None
    }

    fn extract_window_title(text_area: &AxElement) -> Option<String> {
        if let Some(win) = text_area.attr_element("AXWindow") {
            if let Some(title) = win.attr_string("AXTitle") {
                if !title.trim().is_empty() {
                    return Some(title);
                }
            }
        }
        if let Some(win) = ascend_to_role(text_area, "AXWindow", 12) {
            if let Some(title) = win.attr_string("AXTitle") {
                if !title.trim().is_empty() {
                    return Some(title);
                }
            }
        }
        None
    }

    fn rect_contains_point(rect: &CGRect, pt: CGPoint) -> bool {
        pt.x >= rect.origin.x
            && pt.x <= rect.origin.x + rect.size.width
            && pt.y >= rect.origin.y
            && pt.y <= rect.origin.y + rect.size.height
    }

    /// Diagnostic probe for `rexkit doctor` and real-machine verification.
    pub fn probe_rex_ax() -> Result<Value> {
        let ax_trusted = is_process_trusted();
        let rex_pids = find_rex_pids();
        let frontmost = frontmost_app_info();

        if !ax_trusted {
            let primary_pid = rex_pids.first().copied();
            return Ok(json!({
                "platform": "macos",
                "accessibility_trusted": false,
                "ax_trusted": false,
                "rex_running": !rex_pids.is_empty(),
                "rex_pid": primary_pid,
                "rex_pids": rex_pids,
                "frontmost_bundle_id": frontmost.as_ref().map(|(b, _)| b),
                "windows": [],
                "text_areas_found": 0,
                "range_for_position_ok": false,
                "bounds_for_range_ok": false,
                "probe_sample": null,
                "ok": false,
                "hint": "Grant Accessibility permission to your terminal / rexkit in System Settings -> Privacy & Security -> Accessibility"
            }));
        }

        let mut windows_json = Vec::new();
        let mut text_areas_found: usize = 0;
        let mut range_for_position_ok = false;
        let mut bounds_for_range_ok = false;
        let mut probe_sample: Option<Value> = None;

        for &pid in &rex_pids {
            let Some(app) = AxElement::application(pid) else {
                continue;
            };
            for win in app.attr_elements("AXWindows") {
                let win_title = win.attr_string("AXTitle").unwrap_or_default();
                let win_frame = win.frame();
                let mut text_areas = Vec::new();
                collect_text_areas(&win, 0, 10, &mut text_areas);
                let mut ta_json = Vec::new();

                for ta in text_areas {
                    text_areas_found += 1;
                    let block_label = extract_block_label(&ta);
                    let frame = ta.frame();
                    let num_chars = ta.attr_i64("AXNumberOfCharacters");

                    if probe_sample.is_none() {
                        if let Some(f) = frame {
                            if f.size.width > 20.0 && f.size.height > 20.0 {
                                let test_pt = CGPoint::new(
                                    f.origin.x + (f.size.width * 0.2).min(80.0),
                                    f.origin.y + (f.size.height * 0.2).min(80.0),
                                );
                                let range = ta.range_for_position(test_pt);
                                let line_idx =
                                    range.and_then(|r| ta.line_for_index(r.location));
                                let line_range =
                                    line_idx.and_then(|l| ta.range_for_line(l));
                                let line_str_len = line_range
                                    .and_then(|lr| ta.string_for_range(lr))
                                    .map(|s| s.chars().count());
                                let bounds = line_range
                                    .filter(|lr| lr.length > 0)
                                    .and_then(|lr| {
                                        ta.bounds_for_range(CFRange {
                                            location: lr.location,
                                            length: lr.length.min(10).max(1),
                                        })
                                    })
                                    .or_else(|| {
                                        range.and_then(|r| {
                                            ta.bounds_for_range(CFRange {
                                                location: r.location,
                                                length: r.length.max(1),
                                            })
                                        })
                                    });

                                range_for_position_ok = range.is_some();
                                bounds_for_range_ok = bounds.is_some();

                                let copy_at_pos_found = app
                                    .element_at_position(test_pt.x as f32, test_pt.y as f32)
                                    .and_then(|el| ascend_to_role(&el, "AXTextArea", 8))
                                    .is_some();

                                probe_sample = Some(json!({
                                    "pid": pid,
                                    "window_title": win_title,
                                    "block_label": block_label,
                                    "probe_point": { "x": test_pt.x, "y": test_pt.y },
                                    "copy_element_at_position_ok": copy_at_pos_found,
                                    "range": range.map(|r| json!({ "location": r.location, "length": r.length })),
                                    "line_index": line_idx,
                                    "line_char_len": line_str_len,
                                    "bounds": bounds.map(|b| json!({
                                        "x": b.origin.x,
                                        "y": b.origin.y,
                                        "width": b.size.width,
                                        "height": b.size.height
                                    }))
                                }));
                            }
                        }
                    }

                    ta_json.push(json!({
                        "block_label": block_label,
                        "num_chars": num_chars,
                        "frame": frame.map(|f| json!({
                            "x": f.origin.x,
                            "y": f.origin.y,
                            "width": f.size.width,
                            "height": f.size.height
                        }))
                    }));
                }

                windows_json.push(json!({
                    "pid": pid,
                    "title": win_title,
                    "frame": win_frame.map(|f| json!({
                        "x": f.origin.x,
                        "y": f.origin.y,
                        "width": f.size.width,
                        "height": f.size.height
                    })),
                    "text_areas": ta_json
                }));
            }
        }

        let rex_running = !rex_pids.is_empty();
        let primary_pid = rex_pids.first().copied();
        let ok = ax_trusted
            && (!rex_running
                || (text_areas_found > 0 && range_for_position_ok && bounds_for_range_ok));

        Ok(json!({
            "platform": "macos",
            "accessibility_trusted": ax_trusted,
            "ax_trusted": ax_trusted,
            "rex_running": rex_running,
            "rex_pid": primary_pid,
            "rex_pids": rex_pids,
            "frontmost_bundle_id": frontmost.as_ref().map(|(b, _)| b),
            "windows": windows_json,
            "text_areas_found": text_areas_found,
            "range_for_position_ok": range_for_position_ok,
            "bounds_for_range_ok": bounds_for_range_ok,
            "probe_sample": probe_sample,
            "ok": ok
        }))
    }
}

#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a simulated per-UTF-16-code-unit cell grid for a terminal string where CJK wide
    /// characters occupy 2 cells and ASCII occupies 1 cell, wrapping softly at `max_cols` or on
    /// `\n` (returning `None` for `\n`).
    fn build_terminal_cells(
        text: &str,
        origin_x: f64,
        origin_y: f64,
        cell_w: f64,
        line_h: f64,
        max_cols: usize,
    ) -> Vec<Option<ScreenRect>> {
        let mut cells = Vec::new();
        let mut col: usize = 0;
        let mut row: usize = 0;
        for ch in text.chars() {
            let u16_len = ch.len_utf16();
            if ch == '\n' {
                cells.push(None);
                col = 0;
                row += 1;
                continue;
            }
            let width_cells = if (ch as u32) >= 0x2E80 { 2 } else { 1 };
            if col + width_cells > max_cols && col > 0 {
                col = 0;
                row += 1;
            }
            let rect = ScreenRect::new(
                origin_x + (col as f64) * cell_w,
                origin_y + (row as f64) * line_h,
                (width_cells as f64) * cell_w,
                line_h,
            );
            cells.push(Some(rect));
            // Simulate macOS AX behavior where low surrogates carry no standalone rect.
            for _ in 1..u16_len {
                cells.push(None);
            }
            col += width_cells;
        }
        cells
    }

    #[test]
    fn single_line_140_char_cjk_mixed_path_exceeds_1100px_without_truncation() {
        // 140+ UTF-16 chars mixing ASCII and CJK (>1100px wide at 8.5px/cell).
        let path = "/workspace/projects/company-docs/2026-annual-review/departments/engineering/sub-dir/薪资调整确认方案与绩效评估说明归档文档-v2-2026-12-23-final.md";
        assert!(path.encode_utf16().count() >= 120);
        let text = format!("  可以直接转发：{path}");
        let prefix_u16 = "  可以直接转发：".encode_utf16().count();
        let path_u16 = path.encode_utf16().count();

        let cells = build_terminal_cells(&text, 100.0, 200.0, 8.5, 18.5, 220);
        let mut queries = 0usize;
        let rect = resolve_visual_line_span_rect(
            prefix_u16,
            path_u16,
            prefix_u16 + path_u16 - 5,
            |idx| {
                queries += 1;
                cells.get(idx).copied().flatten()
            },
        )
        .expect("single-line long path rect");

        let expected_start = cells[prefix_u16].unwrap();
        let expected_end = cells[prefix_u16 + path_u16 - 1].unwrap();
        let expected_w = (expected_end.x + expected_end.width) - expected_start.x;

        assert!(expected_w > 1100.0, "expected >1100px, got {expected_w}");
        assert!((rect.x - expected_start.x).abs() < 1e-6);
        assert!((rect.width - expected_w).abs() < 1e-6);
        assert!((rect.y - 200.0).abs() < 1e-6);
        assert!(queries <= 4, "single-line fast path should use <=4 queries, used {queries}");
    }

    #[test]
    fn two_line_soft_wrapped_path_highlights_hovered_line_1_or_line_2() {
        let path = "/workspace/demo-repo/.local/work/sub-dir/prefix薪资调整确认文档-2026-12-23.md";
        let text = format!("  可以直接转发：{path}");
        let prefix_u16 = "  可以直接转发：".encode_utf16().count();
        let path_u16 = path.encode_utf16().count();

        // Wrap at 56 columns so the path spans 2 visual lines.
        let cells = build_terminal_cells(&text, 40.0, 120.0, 9.0, 18.0, 56);
        let line1_y = 120.0;
        let line2_y = 138.0;

        // Verify the span truly crosses 2 lines.
        let first_r = cells[prefix_u16].unwrap();
        let last_r = cells[prefix_u16 + path_u16 - 1].unwrap();
        assert!((first_r.y - line1_y).abs() < 1e-6);
        assert!((last_r.y - line2_y).abs() < 1e-6);

        // Hover on line 1 (early in path).
        let hover_l1 = prefix_u16 + 5;
        let r1 = resolve_visual_line_span_rect(prefix_u16, path_u16, hover_l1, |idx| {
            cells.get(idx).copied().flatten()
        })
        .expect("line 1 rect");
        assert!((r1.y - line1_y).abs() < 1e-6);
        assert!((r1.x - first_r.x).abs() < 1e-6);
        // Line 1 segment should reach the last character on row 0.
        let last_on_l1 = (prefix_u16..prefix_u16 + path_u16)
            .filter_map(|i| cells[i])
            .filter(|r| (r.y - line1_y).abs() < 1e-6)
            .last()
            .unwrap();
        assert!(((r1.x + r1.width) - (last_on_l1.x + last_on_l1.width)).abs() < 1e-6);

        // Hover on line 2 (near end of path, on CJK / suffix).
        let hover_l2 = prefix_u16 + path_u16 - 6;
        let r2 = resolve_visual_line_span_rect(prefix_u16, path_u16, hover_l2, |idx| {
            cells.get(idx).copied().flatten()
        })
        .expect("line 2 rect");
        assert!((r2.y - line2_y).abs() < 1e-6);
        let first_on_l2 = (prefix_u16..prefix_u16 + path_u16)
            .filter_map(|i| cells[i])
            .find(|r| (r.y - line2_y).abs() < 1e-6)
            .unwrap();
        assert!((r2.x - first_on_l2.x).abs() < 1e-6);
        assert!(((r2.x + r2.width) - (last_r.x + last_r.width)).abs() < 1e-6);
        // Cursor cell must lie inside returned rect (ensuring hit_matches_point succeeds).
        let cursor_cell = cells[hover_l2].unwrap();
        assert!(r2.contains_padded(cursor_cell.x + 1.0, cursor_cell.y + 1.0, 0.0));
    }

    #[test]
    fn three_line_wrapped_path_highlights_middle_line_accurately() {
        let path = "/workspace/very-long-org-name/project-alpha/packages/core-runtime/src/modules/documentation/中文标题长路径测试文档-2026-12-23.md";
        let path_u16 = path.encode_utf16().count();

        // Wrap tightly at 45 columns so the path spans 3 visual lines.
        let cells = build_terminal_cells(path, 20.0, 60.0, 8.0, 20.0, 45);
        let line2_y = 80.0;

        let line2_indices: Vec<usize> = (0..path_u16)
            .filter(|&i| cells[i].is_some_and(|r| (r.y - line2_y).abs() < 1e-6))
            .collect();
        assert!(line2_indices.len() >= 10, "expected a substantial middle line");

        let mid_cursor = line2_indices[line2_indices.len() / 2];
        let rect = resolve_visual_line_span_rect(0, path_u16, mid_cursor, |idx| {
            cells.get(idx).copied().flatten()
        })
        .expect("middle line rect");

        let first_l2 = cells[*line2_indices.first().unwrap()].unwrap();
        let last_l2 = cells[*line2_indices.last().unwrap()].unwrap();
        assert!((rect.y - line2_y).abs() < 1e-6);
        assert!((rect.x - first_l2.x).abs() < 1e-6);
        assert!(((rect.x + rect.width) - (last_l2.x + last_l2.width)).abs() < 1e-6);
    }

    #[test]
    fn physical_wrapped_path_with_indent_trims_leading_spaces_on_line_2() {
        let text = "  说明：/workspace/demo/sub-dir/  \n     薪资调整确认文档-2026-12-23.md";
        let span_start = "  说明：".encode_utf16().count();
        let span_len = text.encode_utf16().count() - span_start;
        let cells = build_terminal_cells(text, 10.0, 100.0, 8.0, 18.0, 80);

        let cjk_offset = text.find("薪资").unwrap();
        let cjk_u16 = text[..cjk_offset].encode_utf16().count();
        let rect = resolve_visual_line_span_rect_with_text(
            span_start,
            span_len,
            cjk_u16 + 2,
            Some((0, text)),
            |idx| cells.get(idx).copied().flatten(),
        )
        .expect("physical wrap line 2 rect");

        let expected_start = cells[cjk_u16].unwrap();
        let expected_end = cells[text.encode_utf16().count() - 1].unwrap();
        assert!((rect.y - expected_start.y).abs() < 1e-6);
        assert!((rect.x - expected_start.x).abs() < 1e-6);
        assert!(((rect.x + rect.width) - (expected_end.x + expected_end.width)).abs() < 1e-6);
    }
}
