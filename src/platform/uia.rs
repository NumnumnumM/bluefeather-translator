//! Native COM UI Automation (`IUIAutomation2`) selection reader.
//! Uses prebuilt `IUIAutomationCacheRequest` single-RPC batching, focus-first probing,
//! process/window-class negative caching (with mandatory `CachedIsPassword` security gate),
//! and deferred rich-style extraction so hover badges appear near-instantly.

use crate::core::backend::MAX_DOCUMENT_CHARS;
use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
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
    CUIAutomation8, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationTextPattern, IUIAutomationTextRange, IUIAutomationTreeWalker,
    TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Format,
    UIA_ControlTypePropertyId, UIA_FontWeightAttributeId, UIA_HasKeyboardFocusPropertyId,
    UIA_IsItalicAttributeId, UIA_IsPasswordPropertyId, UIA_IsTextPatternAvailablePropertyId,
    UIA_MenuBarControlTypeId, UIA_NativeWindowHandlePropertyId, UIA_ProcessIdPropertyId,
    UIA_ScrollBarControlTypeId, UIA_SliderControlTypeId, UIA_TabControlTypeId,
    UIA_TabItemControlTypeId, UIA_TextPatternId, UIA_ThumbControlTypeId, UIA_TitleBarControlTypeId,
    UIA_ToolBarControlTypeId, UIA_UnderlineStyleAttributeId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId,
    WindowFromPhysicalPoint, GA_ROOT,
};

const FOCUSED_MAX_ANCESTORS: usize = 8;
const POINT_MAX_ANCESTORS: usize = 16;
const MAX_CHILD_PROBES: usize = 8;
const MAX_CHILD_DEPTH: usize = 2;
const MAX_RANGES: i32 = 32;
const MAX_FORMAT_RUNS: usize = 48;
const FORMAT_BUDGET: Duration = Duration::from_millis(300);
const WALK_BUDGET: Duration = Duration::from_millis(250);
const UIA_RPC_TIMEOUT_MS: u32 = 150;
const NEG_CACHE_TTL: Duration = Duration::from_secs(120);
const NEG_CACHE_MAX_ENTRIES: usize = 32;
const NEG_CACHE_FAIL_THRESHOLD: u8 = 2;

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

/// Fast heuristic deciding whether `text` is a single short word/token (no line breaks,
/// no internal whitespace, `<= 24` chars) where expensive multi-round `TextUnit_Format`
/// rich-style enumeration can be safely skipped.
pub fn should_skip_rich_upgrade(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return false;
    }
    let mut chars = 0usize;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            return false;
        }
        chars += 1;
        if chars > 24 {
            return false;
        }
    }
    true
}

/// Bounded 120s negative cache of `(exe_lower, root_window_class)` pairs whose UIA trees
/// repeatedly lacked `TextPattern`.
///
/// **Security contract**: A negative-cache hit ONLY skips deep ancestor/child tree walks;
/// callers MUST still run a single `CachedIsPassword` security gate on the focused element
/// before returning or falling back to clipboard/OCR.
#[derive(Debug, Default)]
pub struct UiaNegativeCache {
    entries: VecDeque<NegCacheEntry>,
}

#[derive(Debug, Clone)]
struct NegCacheEntry {
    exe: String,
    class_name: String,
    fail_streak: u8,
    updated_at: Instant,
}

impl UiaNegativeCache {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(NEG_CACHE_MAX_ENTRIES),
        }
    }

    fn normalize_key(exe: &str, class_name: &str) -> Option<(String, String)> {
        let e = exe.trim().to_ascii_lowercase();
        let c = class_name.trim().to_string();
        if e.is_empty() && c.is_empty() {
            return None;
        }
        Some((e, c))
    }

    fn evict_expired(&mut self, now: Instant) {
        self.entries
            .retain(|entry| now.saturating_duration_since(entry.updated_at) < NEG_CACHE_TTL);
    }

    /// Returns `true` when `(exe, class_name)` has missed `TextPattern` at least twice
    /// within the 120s TTL window so deep UIA tree walks should be skipped.
    pub fn should_skip_deep_walk(&mut self, exe: &str, class_name: &str, now: Instant) -> bool {
        let Some((e, c)) = Self::normalize_key(exe, class_name) else {
            return false;
        };
        self.evict_expired(now);
        self.entries
            .iter()
            .any(|entry| {
                entry.exe == e
                    && entry.class_name == c
                    && entry.fail_streak >= NEG_CACHE_FAIL_THRESHOLD
            })
    }

    /// Record a non-password UIA miss for `(exe, class_name)`.
    pub fn record_miss(&mut self, exe: &str, class_name: &str, now: Instant) {
        let Some((e, c)) = Self::normalize_key(exe, class_name) else {
            return;
        };
        self.evict_expired(now);
        if let Some(pos) = self
            .entries
            .iter()
            .position(|entry| entry.exe == e && entry.class_name == c)
        {
            let mut entry = self.entries.remove(pos).unwrap();
            entry.fail_streak = entry.fail_streak.saturating_add(1);
            entry.updated_at = now;
            self.entries.push_back(entry);
            return;
        }
        if self.entries.len() >= NEG_CACHE_MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(NegCacheEntry {
            exe: e,
            class_name: c,
            fail_streak: 1,
            updated_at: now,
        });
    }

    /// Clear any negative-cache entry for `(exe, class_name)` after a real UIA hit.
    pub fn record_hit(&mut self, exe: &str, class_name: &str) {
        let Some((e, c)) = Self::normalize_key(exe, class_name) else {
            return;
        };
        self.entries
            .retain(|entry| !(entry.exe == e && entry.class_name == c));
    }

    /// Evaluate the mandatory negative-cache fast-path decision:
    /// even when deep walk is suppressed, `focused_is_password == true` ALWAYS enforces
    /// immediate password blocking (`is_password: true, suppress_drag_ocr: true`).
    pub fn resolve_fast_path_gate(
        skip_deep_walk: bool,
        focused_is_password: bool,
    ) -> Option<UiaReadOutcome> {
        if focused_is_password {
            return Some(UiaReadOutcome {
                text: None,
                is_password: true,
                suppress_drag_ocr: true,
            });
        }
        if skip_deep_walk {
            return Some(UiaReadOutcome {
                text: None,
                is_password: false,
                suppress_drag_ocr: false,
            });
        }
        None
    }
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

fn window_class_name(hwnd: isize) -> String {
    if hwnd == 0 {
        return String::new();
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(HWND(hwnd as _), &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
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

fn cached_or_current_pid(el: &IUIAutomationElement) -> Option<u32> {
    unsafe {
        el.CachedProcessId()
            .or_else(|_| el.CurrentProcessId())
            .ok()
            .map(|p| p as u32)
    }
}

fn cached_or_current_is_password(el: &IUIAutomationElement) -> bool {
    unsafe {
        el.CachedIsPassword()
            .or_else(|_| el.CurrentIsPassword())
            .is_ok_and(|b| b.as_bool())
    }
}

fn cached_or_current_has_focus(el: &IUIAutomationElement) -> bool {
    unsafe {
        el.CachedHasKeyboardFocus()
            .or_else(|_| el.CurrentHasKeyboardFocus())
            .is_ok_and(|b| b.as_bool())
    }
}

fn cached_or_current_control_type(el: &IUIAutomationElement) -> Option<i32> {
    unsafe {
        el.CachedControlType()
            .or_else(|_| el.CurrentControlType())
            .ok()
            .map(|c| c.0)
    }
}

fn cached_is_text_pattern_available(el: &IUIAutomationElement) -> Option<bool> {
    let var = unsafe { el.GetCachedPropertyValue(UIA_IsTextPatternAvailablePropertyId).ok()? };
    bool::try_from(&var).ok()
}

fn element_root_matches_target(
    el: &IUIAutomationElement,
    target_hwnd: isize,
    point_root_verified: bool,
) -> bool {
    if target_hwnd == 0 {
        return false;
    }
    let native_hwnd = unsafe {
        el.CachedNativeWindowHandle()
            .or_else(|_| el.CurrentNativeWindowHandle())
    };
    if let Ok(native_hwnd) = native_hwnd {
        if !native_hwnd.0.is_null() {
            let root = unsafe { GetAncestor(native_hwnd, GA_ROOT) };
            let effective = if root.0.is_null() { native_hwnd } else { root };
            return effective.0 as isize == target_hwnd;
        }
    }
    point_root_verified
}

fn build_cache_request(automation: &IUIAutomation2) -> Result<IUIAutomationCacheRequest, String> {
    unsafe {
        let req = automation
            .CreateCacheRequest()
            .map_err(|_| "无法初始化 Windows 辅助功能缓存请求。".to_string())?;
        let _ = req.AddProperty(UIA_ProcessIdPropertyId);
        let _ = req.AddProperty(UIA_NativeWindowHandlePropertyId);
        let _ = req.AddProperty(UIA_IsPasswordPropertyId);
        let _ = req.AddProperty(UIA_ControlTypePropertyId);
        let _ = req.AddProperty(UIA_IsTextPatternAvailablePropertyId);
        let _ = req.AddProperty(UIA_HasKeyboardFocusPropertyId);
        let _ = req.AddPattern(UIA_TextPatternId);
        Ok(req)
    }
}

pub struct UiaReader {
    automation: IUIAutomation2,
    walker: IUIAutomationTreeWalker,
    cache_request: IUIAutomationCacheRequest,
    mixed_value: Option<windows::core::IUnknown>,
    neg_cache: Mutex<UiaNegativeCache>,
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
            let _ = automation.SetConnectionTimeout(UIA_RPC_TIMEOUT_MS);
            let _ = automation.SetTransactionTimeout(UIA_RPC_TIMEOUT_MS);
            let walker = automation
                .RawViewWalker()
                .map_err(|_| "无法读取 Windows 辅助功能树。".to_string())?;
            let cache_request = build_cache_request(&automation)?;
            let mixed_value = automation.ReservedMixedAttributeValue().ok();
            Ok(Self {
                automation,
                walker,
                cache_request,
                mixed_value,
                neg_cache: Mutex::new(UiaNegativeCache::new()),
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

    fn resolve_target_context(target_hwnd: isize, target_exe: Option<&str>) -> (u32, String) {
        let mut target_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(HWND(target_hwnd as _), Some(&mut target_pid));
        }
        let exe = match target_exe {
            Some(name) if !name.is_empty() => name.to_ascii_lowercase(),
            _ => process_name_for_pid(target_pid),
        };
        (target_pid, exe)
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
        self.read_with_status_fast(target_hwnd, x, y, rich, None, true)
    }

    /// Fast UIA selection probe accepting a pre-resolved `target_exe` (avoiding repeated
    /// `OpenProcess` calls) and `check_drag_ocr_control` (skipping non-text chrome inspection
    /// when Drag-OCR is not applicable).
    ///
    /// Order:
    /// 1. `GetFocusedElementBuildCache` (single RPC with cached PID/HWND/IsPassword/ControlType/TextPattern).
    /// 2. 120s process/window-class negative cache skips deep walks after 2 consecutive misses,
    ///    while ALWAYS running the mandatory `CachedIsPassword` security gate on the focused element.
    /// 3. Bounded `ElementFromPointBuildCache` + ancestor/child walk fallback.
    pub fn read_with_status_fast(
        &self,
        target_hwnd: isize,
        x: i32,
        y: i32,
        rich: bool,
        target_exe: Option<&str>,
        check_drag_ocr_control: bool,
    ) -> UiaReadOutcome {
        let pt = POINT { x, y };
        if !Self::window_matches(target_hwnd, pt) {
            return UiaReadOutcome {
                text: None,
                is_password: false,
                suppress_drag_ocr: true,
            };
        }

        let now = Instant::now();
        let deadline = now + WALK_BUDGET;
        let (target_pid, exe_name) = Self::resolve_target_context(target_hwnd, target_exe);
        let root_class = window_class_name(target_hwnd);
        let skip_deep_walk = self
            .neg_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .should_skip_deep_walk(&exe_name, &root_class, now);

        let mut text: Option<RichText> = None;
        let mut is_password = false;

        // Step 1 (Focus-first + mandatory CachedIsPassword security gate):
        // Even on a negative-cache hit, we ALWAYS probe GetFocusedElementBuildCache once so
        // password fields are 100% blocked and never leak to silent clipboard or Drag-OCR.
        let focused_el = unsafe {
            self.automation
                .GetFocusedElementBuildCache(&self.cache_request)
                .ok()
        };
        if let Some(focused) = focused_el {
            let self_pid = std::process::id();
            let mut cached_elem_pid = 0u32;
            let mut cached_elem_exe = String::new();
            let allowed = Self::element_pid_allowed(
                &focused,
                target_hwnd,
                target_pid,
                &exe_name,
                self_pid,
                false,
                &mut cached_elem_pid,
                &mut cached_elem_exe,
            );
            if allowed && cached_or_current_is_password(&focused) {
                return UiaReadOutcome {
                    text: None,
                    is_password: true,
                    suppress_drag_ocr: true,
                };
            }
            if allowed {
                if let Some(rt) = self.extract_text_pattern(&focused, rich) {
                    text = Some(rt);
                } else if !skip_deep_walk {
                    // Walk remaining focused ancestors (starting from parent since `focused` was checked)
                    let parent = unsafe {
                        self.walker
                            .GetParentElementBuildCache(&focused, &self.cache_request)
                            .ok()
                    };
                    let (ft, fp) = self.walk_ancestors(
                        parent,
                        target_hwnd,
                        target_pid,
                        &exe_name,
                        rich,
                        false,
                        FOCUSED_MAX_ANCESTORS.saturating_sub(1),
                        deadline,
                    );
                    if fp {
                        is_password = true;
                    } else {
                        text = ft;
                    }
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

        if text.is_some() {
            self.neg_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_hit(&exe_name, &root_class);
            if Self::window_matches(target_hwnd, pt) {
                return UiaReadOutcome {
                    text,
                    is_password: false,
                    suppress_drag_ocr: false,
                };
            }
            return UiaReadOutcome {
                text: None,
                is_password: false,
                suppress_drag_ocr: true,
            };
        }

        // Negative-cache fast exit (after mandatory focused CachedIsPassword check passed).
        if skip_deep_walk {
            let suppress_drag_ocr = if check_drag_ocr_control && Instant::now() < deadline {
                let hit = unsafe {
                    self.automation
                        .ElementFromPointBuildCache(pt, &self.cache_request)
                        .ok()
                };
                if hit.as_ref().is_some_and(cached_or_current_is_password) {
                    return UiaReadOutcome {
                        text: None,
                        is_password: true,
                        suppress_drag_ocr: true,
                    };
                }
                self.element_is_non_text_ui_control(hit.as_ref(), deadline)
            } else {
                false
            };
            return UiaReadOutcome {
                text: None,
                is_password: false,
                suppress_drag_ocr,
            };
        }

        // Step 2: Bounded ElementFromPointBuildCache + ancestor walk.
        let mut hit_elem: Option<IUIAutomationElement> = None;
        if Instant::now() < deadline && Self::window_matches(target_hwnd, pt) {
            hit_elem = unsafe {
                self.automation
                    .ElementFromPointBuildCache(pt, &self.cache_request)
                    .ok()
            };
            let (pt_text, pt_pw) = self.walk_ancestors(
                hit_elem.clone(),
                target_hwnd,
                target_pid,
                &exe_name,
                rich,
                true,
                POINT_MAX_ANCESTORS,
                deadline,
            );
            if pt_pw {
                is_password = true;
            } else {
                text = pt_text;
            }
        }

        // Step 3: Bounded shallow child probe on the hit container (e.g. Electron/CEF/PDF).
        if text.is_none()
            && !is_password
            && Instant::now() < deadline
            && Self::window_matches(target_hwnd, pt)
        {
            if let Some(ref root_el) = hit_elem {
                let (ct, cp) = self.probe_children_bounded(
                    root_el,
                    target_hwnd,
                    target_pid,
                    &exe_name,
                    rich,
                    true,
                    deadline,
                );
                if cp {
                    is_password = true;
                } else {
                    text = ct;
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
            self.neg_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_hit(&exe_name, &root_class);
            UiaReadOutcome {
                text,
                is_password: false,
                suppress_drag_ocr: false,
            }
        } else {
            self.neg_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_miss(&exe_name, &root_class, Instant::now());
            let suppress_drag_ocr = if check_drag_ocr_control {
                self.element_is_non_text_ui_control(hit_elem.as_ref(), deadline)
            } else {
                false
            };
            UiaReadOutcome {
                text: None,
                is_password: false,
                suppress_drag_ocr,
            }
        }
    }

    /// Ultra-fast focus-only UIA selection reader for keyboard shortcuts (`Ctrl+Alt+T` /
    /// `Ctrl+Alt+R`), where the mouse pointer need not sit over the selected text and where
    /// terminal emulators like Windows Terminal expose `TextPattern` without sending `Ctrl+C`.
    pub fn read_focused_selection(
        &self,
        target_hwnd: isize,
        rich: bool,
        target_exe: Option<&str>,
    ) -> UiaReadOutcome {
        if target_hwnd == 0
            || unsafe { GetForegroundWindow().0 as isize } != target_hwnd
        {
            return UiaReadOutcome::default();
        }
        let deadline = Instant::now() + WALK_BUDGET;
        let (target_pid, exe_name) = Self::resolve_target_context(target_hwnd, target_exe);
        let Ok(focused) = (unsafe {
            self.automation
                .GetFocusedElementBuildCache(&self.cache_request)
        }) else {
            return UiaReadOutcome::default();
        };
        let (text, is_password) = self.walk_ancestors(
            Some(focused),
            target_hwnd,
            target_pid,
            &exe_name,
            rich,
            false,
            FOCUSED_MAX_ANCESTORS,
            deadline,
        );
        if is_password {
            return UiaReadOutcome {
                text: None,
                is_password: true,
                suppress_drag_ocr: true,
            };
        }
        if text.is_some() && unsafe { GetForegroundWindow().0 as isize } == target_hwnd {
            UiaReadOutcome {
                text,
                is_password: false,
                suppress_drag_ocr: false,
            }
        } else {
            UiaReadOutcome::default()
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
            if let Some(ctrl_type) = cached_or_current_control_type(&el) {
                if is_non_text_drag_ocr_control_type(ctrl_type) {
                    return true;
                }
                if ctrl_type == UIA_WindowControlTypeId.0 {
                    break;
                }
            }
            current = unsafe {
                self.walker
                    .GetParentElementBuildCache(&el, &self.cache_request)
                    .ok()
            };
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
        let Some(elem_pid) = cached_or_current_pid(el) else {
            return true;
        };
        if elem_pid != 0 && elem_pid == self_pid {
            return false;
        }
        // Short-circuit: when elem_pid matches target_pid directly, skip the cross-process
        // NativeWindowHandle / OpenProcess lookups completely.
        if elem_pid == target_pid {
            return true;
        }
        let root_ok = element_root_matches_target(el, target_hwnd, point_root_verified);
        let elem_exe = if root_ok || target_exe.eq_ignore_ascii_case("applicationframehost.exe") {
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

    #[allow(clippy::too_many_arguments)]
    fn walk_ancestors(
        &self,
        mut current: Option<IUIAutomationElement>,
        target_hwnd: isize,
        target_pid: u32,
        target_exe: &str,
        rich: bool,
        point_root_verified: bool,
        max_steps: usize,
        deadline: Instant,
    ) -> (Option<RichText>, bool) {
        let self_pid = std::process::id();
        let mut cached_elem_pid: u32 = 0;
        let mut cached_elem_exe = String::new();
        for _ in 0..max_steps {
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
                target_exe,
                self_pid,
                point_root_verified,
                &mut cached_elem_pid,
                &mut cached_elem_exe,
            ) {
                break;
            }
            if cached_or_current_is_password(&el) {
                return (None, true);
            }
            if let Some(rt) = self.extract_text_pattern(&el, rich) {
                return (Some(rt), false);
            }
            current = unsafe {
                self.walker
                    .GetParentElementBuildCache(&el, &self.cache_request)
                    .ok()
            };
        }
        (None, false)
    }

    /// Bounded breadth-first child probe for containers (e.g. Electron/CEF/Qt document wrappers)
    /// that don't expose `UIA_TextPatternId` on the outer hit node themselves.
    #[allow(clippy::too_many_arguments)]
    fn probe_children_bounded(
        &self,
        root: &IUIAutomationElement,
        target_hwnd: isize,
        target_pid: u32,
        target_exe: &str,
        rich: bool,
        point_root_verified: bool,
        deadline: Instant,
    ) -> (Option<RichText>, bool) {
        let self_pid = std::process::id();
        let mut cached_elem_pid: u32 = 0;
        let mut cached_elem_exe = String::new();

        let mut queue: VecDeque<(IUIAutomationElement, usize)> = VecDeque::new();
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
            let mut child = unsafe {
                self.walker
                    .GetFirstChildElementBuildCache(&node, &self.cache_request)
                    .ok()
            };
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
                    target_exe,
                    self_pid,
                    point_root_verified,
                    &mut cached_elem_pid,
                    &mut cached_elem_exe,
                ) {
                    if cached_or_current_is_password(&el) {
                        return (None, true);
                    }
                    let has_focus = cached_or_current_has_focus(&el);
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
                child = unsafe {
                    self.walker
                        .GetNextSiblingElementBuildCache(&el, &self.cache_request)
                        .ok()
                };
            }
        }
        (fallback_hit, false)
    }

    fn extract_text_pattern(
        &self,
        el: &IUIAutomationElement,
        rich: bool,
    ) -> Option<RichText> {
        if cached_is_text_pattern_available(el) == Some(false) {
            return None;
        }
        let pattern: IUIAutomationTextPattern = unsafe {
            let raw = el
                .GetCachedPattern(UIA_TextPatternId)
                .or_else(|_| el.GetCurrentPattern(UIA_TextPatternId))
                .ok()?;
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
                if rich && !should_skip_rich_upgrade(&content) && Instant::now() < deadline {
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

    #[test]
    fn negative_cache_triggers_after_two_misses_expires_at_120s_and_never_bypasses_password_gate() {
        let mut cache = UiaNegativeCache::new();
        let t0 = Instant::now();

        // 1st miss does not suppress deep walk yet
        assert!(!cache.should_skip_deep_walk("WeChat.exe", "WeChatMainWndForPC", t0));
        cache.record_miss("WeChat.exe", "WeChatMainWndForPC", t0);
        assert!(!cache.should_skip_deep_walk("wechat.exe", "WeChatMainWndForPC", t0));

        // 2nd consecutive miss activates 120s suppression (case-insensitive exe)
        cache.record_miss("wechat.exe", "WeChatMainWndForPC", t0 + Duration::from_secs(1));
        assert!(cache.should_skip_deep_walk(
            "WECHAT.EXE",
            "WeChatMainWndForPC",
            t0 + Duration::from_secs(2)
        ));

        // Different window class in the same exe is NOT suppressed
        assert!(!cache.should_skip_deep_walk(
            "wechat.exe",
            "Chrome_WidgetWin_1",
            t0 + Duration::from_secs(2)
        ));

        // Security invariant: even when negative cache says skip_deep_walk == true,
        // focused_is_password == true MUST ALWAYS block with is_password = true!
        let pw_outcome = UiaNegativeCache::resolve_fast_path_gate(true, true)
            .expect("password gate must return blocking outcome");
        assert!(pw_outcome.is_password);
        assert!(pw_outcome.suppress_drag_ocr);
        assert!(pw_outcome.text.is_none());

        let non_pw_skip = UiaNegativeCache::resolve_fast_path_gate(true, false)
            .expect("non-password negative cache hit should fast-skip");
        assert!(!non_pw_skip.is_password);
        assert!(non_pw_skip.text.is_none());

        // TTL expiry after 120s re-enables probing
        assert!(!cache.should_skip_deep_walk(
            "wechat.exe",
            "WeChatMainWndForPC",
            t0 + Duration::from_secs(122)
        ));

        // Recording a hit clears the negative entry immediately
        cache.record_miss("qq.exe", "TXGuiFoundation", t0);
        cache.record_miss("qq.exe", "TXGuiFoundation", t0);
        assert!(cache.should_skip_deep_walk("qq.exe", "TXGuiFoundation", t0));
        cache.record_hit("QQ.exe", "TXGuiFoundation");
        assert!(!cache.should_skip_deep_walk("qq.exe", "TXGuiFoundation", t0));
    }

    #[test]
    fn should_skip_rich_upgrade_skips_short_single_tokens_and_preserves_phrases_and_multiline() {
        assert!(should_skip_rich_upgrade(""));
        assert!(should_skip_rich_upgrade("   "));
        assert!(should_skip_rich_upgrade("ephemeral"));
        assert!(should_skip_rich_upgrade("  hyperparameter  "));
        assert!(should_skip_rich_upgrade("蓝羽翻译"));
        assert!(!should_skip_rich_upgrade("hello world"));
        assert!(!should_skip_rich_upgrade("line1\nline2"));
        assert!(!should_skip_rich_upgrade(
            "supercalifragilisticexpialidocious"
        ));
    }

    #[test]
    fn uia_reader_builds_cache_request_cleanly() {
        let reader = UiaReader::new().expect("UiaReader with BuildCache should initialize");
        // Zero HWND safely returns empty outcome without panicking
        let out = reader.read_focused_selection(0, false, Some("notepad.exe"));
        assert!(out.text.is_none());
        assert!(!out.is_password);
    }
}
