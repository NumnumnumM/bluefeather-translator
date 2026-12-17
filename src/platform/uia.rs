//! Native COM UI Automation (`IUIAutomation2`) selection reader.
//! Uses zero dynamic ctypes vtable overhead and supports deferred rich-style extraction
//! so hover badges appear near-instantly without wasting 400ms on unused format queries.

use crate::core::backend::MAX_DOCUMENT_CHARS;
use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};
use std::path::Path;
use std::time::{Duration, Instant};
use windows::core::{Interface, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, POINT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationElement, IUIAutomationTextPattern,
    IUIAutomationTextRange, IUIAutomationTreeWalker, TextPatternRangeEndpoint_End,
    TextPatternRangeEndpoint_Start, TextUnit_Format, UIA_FontWeightAttributeId,
    UIA_IsItalicAttributeId, UIA_MenuBarControlTypeId, UIA_ScrollBarControlTypeId,
    UIA_SliderControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId, UIA_TextPatternId,
    UIA_ThumbControlTypeId, UIA_TitleBarControlTypeId, UIA_ToolBarControlTypeId,
    UIA_UnderlineStyleAttributeId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, WindowFromPhysicalPoint, GA_ROOT,
};

const MAX_ANCESTORS: usize = 24;
const MAX_CHILD_PROBES: usize = 12;
const MAX_CHILD_DEPTH: usize = 2;
const MAX_RANGES: i32 = 32;
const MAX_FORMAT_RUNS: usize = 48;
const FORMAT_BUDGET: Duration = Duration::from_millis(350);
const WALK_BUDGET: Duration = Duration::from_millis(650);

/// Result of a UI Automation selection probe, explicitly carrying password-field status and
/// whether the hit element belongs to a non-text interactive chrome control (scrollbar, slider,
/// thumb, title bar, menu bar, toolbar, tab bar) where drag-OCR badges must be suppressed.
#[derive(Debug, Clone, Default)]
pub struct UiaReadOutcome {
    pub text: Option<RichText>,
    pub is_password: bool,
    pub suppress_drag_ocr: bool,
}

/// Returns `true` when `control_type_id` is a non-text interactive UI chrome control
/// (scrollbar, slider, thumb, title bar, menu bar, toolbar, tab/tab-item) where dragging
/// should never pop up the Drag-OCR translation badge.
pub fn is_non_text_drag_ocr_control_type(control_type_id: i32) -> bool {
    control_type_id == UIA_ScrollBarControlTypeId.0
        || control_type_id == UIA_SliderControlTypeId.0
        || control_type_id == UIA_ThumbControlTypeId.0
        || control_type_id == UIA_TitleBarControlTypeId.0
        || control_type_id == UIA_MenuBarControlTypeId.0
        || control_type_id == UIA_ToolBarControlTypeId.0
        || control_type_id == UIA_TabControlTypeId.0
        || control_type_id == UIA_TabItemControlTypeId.0
}

/// Returns `true` iff `CoInitializeEx` returned `S_OK` (0) or `S_FALSE` (1),
/// meaning this thread's COM initialization count was incremented and must be balanced
/// by `CoUninitialize()`. Negative errors such as `RPC_E_CHANGED_MODE` MUST NOT uninit.
fn com_hr_needs_uninit(hr: i32) -> bool {
    hr == 0 || hr == 1
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: com_hr_needs_uninit(hr.0),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn process_name_for_pid(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default()
    }
}

/// Decide whether a UIA element owned by `elem_pid` (`elem_exe`) belongs to the target foreground
/// window `target_pid` (`target_exe`), allowing:
/// - same-PID elements,
/// - cross-process child renderers whose root HWND (`GetAncestor(..., GA_ROOT)`) is verified to be
///   `target_hwnd` (e.g. CEF / Electron / Firefox / sandboxed PDF child views),
/// - UWP hosts (`ApplicationFrameHost.exe`) and embedded WebView2 (`msedgewebview2.exe`).
///
/// Always rejects our own process (`self_pid`).
pub fn pid_matches_or_hosted_in_window(
    target_pid: u32,
    target_exe: &str,
    elem_pid: u32,
    elem_exe: &str,
    self_pid: u32,
    root_hwnd_matches_target: bool,
) -> bool {
    if elem_pid != 0 && elem_pid == self_pid {
        return false;
    }
    if target_pid == 0 || elem_pid == target_pid {
        return true;
    }
    if root_hwnd_matches_target {
        return true;
    }
    if target_exe.eq_ignore_ascii_case("applicationframehost.exe") {
        return true;
    }
    if elem_exe.eq_ignore_ascii_case("msedgewebview2.exe") {
        return true;
    }
    false
}

/// Backward-compatible PID/host check when root-window containment is not independently verified.
#[cfg(test)]
fn pid_matches_or_hosted(
    target_pid: u32,
    target_exe: &str,
    elem_pid: u32,
    elem_exe: &str,
    self_pid: u32,
) -> bool {
    pid_matches_or_hosted_in_window(target_pid, target_exe, elem_pid, elem_exe, self_pid, false)
}

fn element_root_matches_target(
    el: &IUIAutomationElement,
    target_hwnd: isize,
    point_root_verified: bool,
) -> bool {
    if target_hwnd == 0 {
        return false;
    }
    if let Ok(native_hwnd) = unsafe { el.CurrentNativeWindowHandle() } {
        if !native_hwnd.0.is_null() {
            let root = unsafe { GetAncestor(native_hwnd, GA_ROOT) };
            let effective = if root.0.is_null() { native_hwnd } else { root };
            return effective.0 as isize == target_hwnd;
        }
    }
    point_root_verified
}

pub struct UiaReader {
    automation: IUIAutomation2,
    walker: IUIAutomationTreeWalker,
    mixed_value: Option<windows::core::IUnknown>,
    // Declared LAST so COM interface pointers release before `CoUninitialize()` runs.
    _com: ComGuard,
}

impl UiaReader {
    pub fn new() -> Result<Self, String> {
        let com = ComGuard::init_mta();
        unsafe {
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .map_err(|_| "无法连接 Windows 辅助功能。".to_string())?;
            let _ = automation.SetAutoSetFocus(false);
            let _ = automation.SetConnectionTimeout(500);
            let _ = automation.SetTransactionTimeout(500);
            let walker = automation
                .RawViewWalker()
                .map_err(|_| "无法读取 Windows 辅助功能树。".to_string())?;
            let mixed_value = automation.ReservedMixedAttributeValue().ok();
            Ok(Self {
                automation,
                walker,
                mixed_value,
                _com: com,
            })
        }
    }

    fn window_matches(target_hwnd: isize, pt: POINT) -> bool {
        if target_hwnd == 0 {
            return false;
        }
        unsafe {
            if GetForegroundWindow().0 as isize != target_hwnd {
                return false;
            }
            let hit = WindowFromPhysicalPoint(pt);
            if hit.0.is_null() {
                return false;
            }
            let root = GetAncestor(hit, GA_ROOT);
            let effective = if root.0.is_null() { hit } else { root };
            effective.0 as isize == target_hwnd
        }
    }

    /// Read foreground selected text. Pass `rich = false` for ultra-fast hover icon trigger,
    /// or `rich = true` to extract bold/italic/underline spans.
    pub fn read(&self, target_hwnd: isize, x: i32, y: i32, rich: bool) -> Option<RichText> {
        self.read_with_status(target_hwnd, x, y, rich).text
    }

    /// Read foreground selected text along with password-field and non-text UI control status
    /// so fallback pipelines (silent clipboard / drag-OCR) never touch password inputs or
    /// misfire on scrollbars, sliders, tabs, toolbars, or title bars.
    pub fn read_with_status(
        &self,
        target_hwnd: isize,
        x: i32,
        y: i32,
        rich: bool,
    ) -> UiaReadOutcome {
        let pt = POINT { x, y };
        if !Self::window_matches(target_hwnd, pt) {
            return UiaReadOutcome {
                text: None,
                is_password: false,
                suppress_drag_ocr: true,
            };
        }
        let deadline = Instant::now() + WALK_BUDGET;
        let elem = unsafe { self.automation.ElementFromPoint(pt).ok() };
        let (mut text, mut is_password) =
            self.from_element(elem.clone(), target_hwnd, rich, true, deadline);

        // When the hit container itself has no TextPattern, probe a bounded number of shallow
        // children (prioritizing keyboard-focused descendants) within the same walk budget.
        if text.is_none()
            && !is_password
            && Instant::now() < deadline
            && Self::window_matches(target_hwnd, pt)
        {
            if let Some(ref root_el) = elem {
                let (ct, cp) =
                    self.probe_children_bounded(root_el, target_hwnd, rich, true, deadline);
                if cp {
                    is_password = true;
                } else {
                    text = ct;
                }
            }
        }

        if text.is_none()
            && !is_password
            && Instant::now() < deadline
            && Self::window_matches(target_hwnd, pt)
        {
            if let Ok(focused) = unsafe { self.automation.GetFocusedElement() } {
                let focused_root_ok = element_root_matches_target(&focused, target_hwnd, false);
                let (ft, fp) =
                    self.from_element(Some(focused), target_hwnd, rich, focused_root_ok, deadline);
                if fp {
                    is_password = true;
                } else {
                    text = ft;
                }
            }
        }

        if is_password {
            return UiaReadOutcome {
                text: None,
                is_password: true,
                suppress_drag_ocr: true,
            };
        }
        if text.is_some() && Self::window_matches(target_hwnd, pt) {
            UiaReadOutcome {
                text,
                is_password: false,
                suppress_drag_ocr: false,
            }
        } else {
            let suppress_drag_ocr = self.element_is_non_text_ui_control(elem.as_ref(), deadline);
            UiaReadOutcome {
                text: None,
                is_password: false,
                suppress_drag_ocr,
            }
        }
    }

    fn element_is_non_text_ui_control(
        &self,
        elem: Option<&IUIAutomationElement>,
        deadline: Instant,
    ) -> bool {
        let mut current = elem.cloned();
        for _ in 0..4 {
            let Some(el) = current.take() else {
                break;
            };
            if Instant::now() > deadline {
                break;
            }
            if let Ok(ctrl_type) = unsafe { el.CurrentControlType() } {
                if is_non_text_drag_ocr_control_type(ctrl_type.0) {
                    return true;
                }
                if ctrl_type.0 == UIA_WindowControlTypeId.0 {
                    break;
                }
            }
            current = unsafe { self.walker.GetParentElement(&el).ok() };
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn element_pid_allowed(
        el: &IUIAutomationElement,
        target_hwnd: isize,
        target_pid: u32,
        target_exe: &str,
        self_pid: u32,
        point_root_verified: bool,
        cached_elem_pid: &mut u32,
        cached_elem_exe: &mut String,
    ) -> bool {
        if target_pid == 0 {
            return true;
        }
        let Ok(pid) = (unsafe { el.CurrentProcessId() }) else {
            return true;
        };
        let elem_pid = pid as u32;
        if elem_pid != 0 && elem_pid == self_pid {
            return false;
        }
        let root_ok = element_root_matches_target(el, target_hwnd, point_root_verified);
        let elem_exe = if elem_pid == target_pid
            || root_ok
            || target_exe.eq_ignore_ascii_case("applicationframehost.exe")
        {
            ""
        } else {
            if elem_pid != *cached_elem_pid {
                *cached_elem_pid = elem_pid;
                *cached_elem_exe = process_name_for_pid(elem_pid);
            }
            cached_elem_exe.as_str()
        };
        pid_matches_or_hosted_in_window(
            target_pid,
            target_exe,
            elem_pid,
            elem_exe,
            self_pid,
            root_ok,
        )
    }

    #[allow(clippy::wrong_self_convention)]
    fn from_element(
        &self,
        mut current: Option<IUIAutomationElement>,
        target_hwnd: isize,
        rich: bool,
        point_root_verified: bool,
        deadline: Instant,
    ) -> (Option<RichText>, bool) {
        let self_pid = std::process::id();
        let mut target_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(HWND(target_hwnd as _), Some(&mut target_pid));
        }
        let target_exe = process_name_for_pid(target_pid);
        let mut cached_elem_pid: u32 = 0;
        let mut cached_elem_exe = String::new();
        for _ in 0..MAX_ANCESTORS {
            let Some(el) = current.take() else {
                break;
            };
            if Instant::now() > deadline
                || unsafe { GetForegroundWindow().0 as isize } != target_hwnd
            {
                break;
            }
            if !Self::element_pid_allowed(
                &el,
                target_hwnd,
                target_pid,
                &target_exe,
                self_pid,
                point_root_verified,
                &mut cached_elem_pid,
                &mut cached_elem_exe,
            ) {
                break;
            }
            if unsafe { el.CurrentIsPassword() }.is_ok_and(|b| b.as_bool()) {
                return (None, true);
            }
            if let Some(rt) = self.extract_text_pattern(&el, rich) {
                return (Some(rt), false);
            }
            current = unsafe { self.walker.GetParentElement(&el).ok() };
        }
        (None, false)
    }

    /// Bounded breadth-first child probe for containers (e.g. Electron/CEF/Qt document wrappers)
    /// that don't expose `UIA_TextPatternId` on the outer hit node themselves.
    fn probe_children_bounded(
        &self,
        root: &IUIAutomationElement,
        target_hwnd: isize,
        rich: bool,
        point_root_verified: bool,
        deadline: Instant,
    ) -> (Option<RichText>, bool) {
        let self_pid = std::process::id();
        let mut target_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(HWND(target_hwnd as _), Some(&mut target_pid));
        }
        let target_exe = process_name_for_pid(target_pid);
        let mut cached_elem_pid: u32 = 0;
        let mut cached_elem_exe = String::new();

        let mut queue: std::collections::VecDeque<(IUIAutomationElement, usize)> =
            std::collections::VecDeque::new();
        queue.push_back((root.clone(), 0));
        let mut visited = 0usize;
        let mut fallback_hit: Option<RichText> = None;

        while let Some((node, depth)) = queue.pop_front() {
            if depth >= MAX_CHILD_DEPTH
                || visited >= MAX_CHILD_PROBES
                || Instant::now() > deadline
                || unsafe { GetForegroundWindow().0 as isize } != target_hwnd
            {
                break;
            }
            let mut child = unsafe { self.walker.GetFirstChildElement(&node).ok() };
            while let Some(el) = child {
                visited += 1;
                if visited > MAX_CHILD_PROBES
                    || Instant::now() > deadline
                    || unsafe { GetForegroundWindow().0 as isize } != target_hwnd
                {
                    return (fallback_hit, false);
                }
                if Self::element_pid_allowed(
                    &el,
                    target_hwnd,
                    target_pid,
                    &target_exe,
                    self_pid,
                    point_root_verified,
                    &mut cached_elem_pid,
                    &mut cached_elem_exe,
                ) {
                    if unsafe { el.CurrentIsPassword() }.is_ok_and(|b| b.as_bool()) {
                        return (None, true);
                    }
                    let has_focus =
                        unsafe { el.CurrentHasKeyboardFocus() }.is_ok_and(|b| b.as_bool());
                    if let Some(rt) = self.extract_text_pattern(&el, rich) {
                        if has_focus {
                            return (Some(rt), false);
                        }
                        if fallback_hit.is_none() {
                            fallback_hit = Some(rt);
                        }
                    } else if depth + 1 < MAX_CHILD_DEPTH {
                        if has_focus {
                            queue.push_front((el.clone(), depth + 1));
                        } else {
                            queue.push_back((el.clone(), depth + 1));
                        }
                    }
                }
                child = unsafe { self.walker.GetNextSiblingElement(&el).ok() };
            }
        }
        (fallback_hit, false)
    }

    fn extract_text_pattern(
        &self,
        el: &IUIAutomationElement,
        rich: bool,
    ) -> Option<RichText> {
        let pattern: IUIAutomationTextPattern = unsafe {
            let raw = el.GetCurrentPattern(UIA_TextPatternId).ok()?;
            raw.cast().ok()?
        };
        let ranges = unsafe { pattern.GetSelection().ok()? };
        let count = unsafe { ranges.Length().ok()? }.min(MAX_RANGES);
        if count <= 0 {
            return None;
        }

        let mut parts: Vec<String> = Vec::new();
        let mut styles: Vec<StyleSpan> = Vec::new();
        let mut remaining = ((MAX_DOCUMENT_CHARS + 1) * 2) as i32;
        let mut char_offset = 0usize;
        let deadline = Instant::now() + FORMAT_BUDGET;

        for idx in 0..count {
            let Ok(span) = (unsafe { ranges.GetElement(idx) }) else {
                continue;
            };
            let Ok(bstr) = (unsafe { span.GetText(remaining) }) else {
                continue;
            };
            let content = bstr.to_string();
            let char_len = content.chars().count();
            if !content.trim().is_empty() {
                if !parts.is_empty() {
                    char_offset += 1; // newline joining noncontiguous selections
                }
                if rich && Instant::now() < deadline {
                    for run in self.range_styles(&span, &content, deadline) {
                        styles.push(StyleSpan::new(
                            char_offset + run.start,
                            char_offset + run.end,
                            run.styles,
                        ));
                    }
                }
                parts.push(content);
                char_offset += char_len;
            }
            remaining -= (char_len as i32) + 1;
            if remaining <= 0 {
                break;
            }
        }

        if parts.is_empty() {
            return None;
        }
        let mut result = RichText::new(parts.join("\n"), styles);
        if !rich {
            result = result.strip();
        }
        let capped_len = result.char_len().min(MAX_DOCUMENT_CHARS + 1);
        Some(result.slice_chars(0, capped_len))
    }

    fn query_styles(
        &self,
        span: &IUIAutomationTextRange,
        deadline: Instant,
    ) -> (InlineStyle, bool) {
        let mut st = InlineStyle::NONE;
        let mut mixed = false;
        let attrs = [
            (InlineStyle::BOLD, UIA_FontWeightAttributeId, false, 600),
            (InlineStyle::ITALIC, UIA_IsItalicAttributeId, true, 1),
            (InlineStyle::UNDERLINE, UIA_UnderlineStyleAttributeId, false, 1),
        ];
        for (flag, attr_id, is_bool, threshold) in attrs {
            if Instant::now() >= deadline {
                break;
            }
            let Ok(var) = (unsafe { span.GetAttributeValue(attr_id) }) else {
                continue;
            };
            if let Ok(unk) = windows::core::IUnknown::try_from(&var) {
                if self.mixed_value.as_ref().is_some_and(|mv| *mv == unk) {
                    mixed = true;
                }
            } else if is_bool {
                if bool::try_from(&var).unwrap_or(false) {
                    st = st.union(flag);
                }
            } else if i32::try_from(&var).unwrap_or(0) >= threshold {
                st = st.union(flag);
            }
        }
        (st, mixed)
    }

    fn range_styles(
        &self,
        span: &IUIAutomationTextRange,
        content: &str,
        deadline: Instant,
    ) -> Vec<StyleSpan> {
        let (uniform, mixed) = self.query_styles(span, deadline);
        if mixed && Instant::now() < deadline {
            if let Some(runs) = self.format_runs(span, content, uniform, deadline) {
                return runs;
            }
        }
        if !uniform.is_empty() {
            vec![StyleSpan::new(0, content.chars().count(), uniform)]
        } else {
            Vec::new()
        }
    }

    fn format_runs(
        &self,
        span: &IUIAutomationTextRange,
        content: &str,
        uniform: InlineStyle,
        deadline: Instant,
    ) -> Option<Vec<StyleSpan>> {
        let cursor = unsafe { span.Clone().ok()? };
        unsafe {
            cursor
                .MoveEndpointByRange(
                    TextPatternRangeEndpoint_End,
                    span,
                    TextPatternRangeEndpoint_Start,
                )
                .ok()?;
        }
        let content_chars = content.chars().count();
        let mut byte_offset = 0usize;
        let mut char_offset = 0usize;
        let mut runs = Vec::new();

        for _ in 0..MAX_FORMAT_RUNS {
            if Instant::now() >= deadline {
                return None;
            }
            let moved = unsafe {
                cursor
                    .MoveEndpointByUnit(TextPatternRangeEndpoint_End, TextUnit_Format, 1)
                    .ok()?
            };
            let mut end_cmp = unsafe {
                cursor
                    .CompareEndpoints(
                        TextPatternRangeEndpoint_End,
                        span,
                        TextPatternRangeEndpoint_End,
                    )
                    .ok()?
            };
            if moved == 0 || end_cmp > 0 {
                unsafe {
                    cursor
                        .MoveEndpointByRange(
                            TextPatternRangeEndpoint_End,
                            span,
                            TextPatternRangeEndpoint_End,
                        )
                        .ok()?;
                }
                end_cmp = 0;
            }
            let max_chars = ((content_chars.saturating_sub(char_offset)) * 2).max(1) as i32;
            let raw_piece = unsafe { cursor.GetText(max_chars).ok()? }.to_string();
            let piece: String = raw_piece
                .chars()
                .take(content_chars.saturating_sub(char_offset))
                .collect();
            if piece.is_empty() {
                return None;
            }
            let rel = content[byte_offset..].find(&piece)?;
            if !content[byte_offset..byte_offset + rel].trim().is_empty() {
                return None;
            }
            let (st, still_mixed) = self.query_styles(&cursor, deadline);
            if still_mixed || Instant::now() >= deadline {
                return None;
            }
            let gap_chars = content[byte_offset..byte_offset + rel].chars().count();
            let piece_chars = piece.chars().count();
            let run_start = char_offset + gap_chars;
            let run_end = run_start + piece_chars;
            let combined = st.union(uniform);
            if !combined.is_empty() {
                runs.push(StyleSpan::new(run_start, run_end, combined));
            }
            byte_offset += rel + piece.len();
            char_offset = run_end;
            if char_offset >= content_chars || end_cmp == 0 {
                return if content[byte_offset..].trim().is_empty() {
                    Some(runs)
                } else {
                    None
                };
            }
            unsafe {
                cursor
                    .MoveEndpointByRange(
                        TextPatternRangeEndpoint_Start,
                        &cursor,
                        TextPatternRangeEndpoint_End,
                    )
                    .ok()?;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn com_hr_needs_uninit_matches_only_s_ok_and_s_false() {
        assert!(com_hr_needs_uninit(0)); // S_OK
        assert!(com_hr_needs_uninit(1)); // S_FALSE
        assert!(!com_hr_needs_uninit(0x8001_0106u32 as i32)); // RPC_E_CHANGED_MODE
        assert!(!com_hr_needs_uninit(0x8007_000Eu32 as i32)); // E_OUTOFMEMORY
        assert!(!com_hr_needs_uninit(-1));
    }

    #[test]
    fn pid_matches_or_hosted_allows_uwp_and_webview2_but_rejects_unrelated_and_self() {
        let self_pid = 9999;
        // Same PID always allowed (unless self)
        assert!(pid_matches_or_hosted(100, "notepad.exe", 100, "notepad.exe", self_pid));
        // Unrelated cross-process element rejected
        assert!(!pid_matches_or_hosted(100, "notepad.exe", 200, "explorer.exe", self_pid));
        // UWP frame host allows child UWP app PID
        assert!(pid_matches_or_hosted(
            100,
            "ApplicationFrameHost.exe",
            300,
            "systemsettings.exe",
            self_pid
        ));
        // Desktop host embedding WebView2 allows msedgewebview2.exe elements
        assert!(pid_matches_or_hosted(
            100,
            "olk.exe",
            400,
            "msedgewebview2.exe",
            self_pid
        ));
        // Own process PID is always rejected even under ApplicationFrameHost or matching root HWND
        assert!(!pid_matches_or_hosted(
            100,
            "applicationframehost.exe",
            self_pid,
            "bluefeather-translator.exe",
            self_pid
        ));
        assert!(!pid_matches_or_hosted_in_window(
            100,
            "electron.exe",
            self_pid,
            "bluefeather-translator.exe",
            self_pid,
            true
        ));
    }

    #[test]
    fn pid_matches_or_hosted_in_window_allows_sandboxed_cef_electron_firefox_pdf_renderers() {
        let self_pid = 9999;
        // Sandboxed Electron / CEF / Firefox / PDF child renderers inside target root HWND
        for (host, child) in [
            ("code.exe", "code.exe"),
            ("firefox.exe", "firefox.exe"),
            ("wechat.exe", "wechatappex.exe"),
            ("wps.exe", "wpspdf.exe"),
            ("notion.exe", "cef_renderer.exe"),
        ] {
            assert!(
                pid_matches_or_hosted_in_window(100, host, 250, child, self_pid, true),
                "expected cross-process child {child} inside verified root {host} to be allowed"
            );
            assert!(
                !pid_matches_or_hosted_in_window(100, host, 250, child, self_pid, false),
                "unverified cross-process child {child} must stay rejected"
            );
        }
    }

    #[test]
    fn non_text_drag_ocr_control_types_suppress_chrome_and_allow_document_surfaces() {
        use windows::Win32::UI::Accessibility::{
            UIA_CustomControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
            UIA_ImageControlTypeId, UIA_PaneControlTypeId, UIA_TextControlTypeId,
        };
        for blocked in [
            UIA_ScrollBarControlTypeId,
            UIA_SliderControlTypeId,
            UIA_ThumbControlTypeId,
            UIA_TitleBarControlTypeId,
            UIA_MenuBarControlTypeId,
            UIA_ToolBarControlTypeId,
            UIA_TabControlTypeId,
            UIA_TabItemControlTypeId,
        ] {
            assert!(
                is_non_text_drag_ocr_control_type(blocked.0),
                "expected control type {} to suppress drag OCR",
                blocked.0
            );
        }
        for allowed in [
            UIA_DocumentControlTypeId,
            UIA_TextControlTypeId,
            UIA_PaneControlTypeId,
            UIA_ImageControlTypeId,
            UIA_CustomControlTypeId,
            UIA_EditControlTypeId,
        ] {
            assert!(
                !is_non_text_drag_ocr_control_type(allowed.0),
                "expected document/canvas control type {} to allow drag OCR",
                allowed.0
            );
        }
    }
}
