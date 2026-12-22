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
        /// If the span covers a tall multi-line region (such as a large Mermaid fenced block),
        /// falls back to the hovered line bounds so the underline sits cleanly under the cursor.
        pub fn bounds_for_relative_span(&self, span_utf16: (usize, usize)) -> Option<CGRect> {
            let (rel_start, rel_len) = span_utf16;
            let global_loc = (self.window_start_utf16 + rel_start) as CFIndex;
            let global_len = rel_len.max(1) as CFIndex;
            let global_range = CFRange {
                location: global_loc,
                length: global_len,
            };

            if let Some(rect) = self.ax_element.bounds_for_range(global_range) {
                if rect.size.height <= 64.0 {
                    return Some(rect);
                }
            }

            // Fallback: clamp to the hovered line's range intersecting the span.
            if let Some(line_range) = self.ax_element.range_for_line(self.line_index) {
                let line_start = line_range.location;
                let line_end = line_range.location + line_range.length;
                let span_end = global_loc + global_len;
                let clamped_start = global_loc.max(line_start).min(line_end.saturating_sub(1));
                let clamped_end = span_end.min(line_end).max(clamped_start + 1);
                let trimmed_len = (clamped_end - clamped_start).min(80).max(1);
                if let Some(rect) = self.ax_element.bounds_for_range(CFRange {
                    location: clamped_start,
                    length: trimmed_len,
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
