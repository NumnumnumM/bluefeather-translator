//! Blocking Win32 global hotkey manager (`GetMessageW` — 0.00% idle CPU!).
//!
//! Registers each hotkey slot independently so a single conflict never disables
//! the other hotkeys or kills the listener thread, supports temporary `suspend()`
//! / `resume()` for hotkey recording dialogs, and enforces bounded timeouts on all
//! cross-thread commands so the UI thread can never deadlock.

use crate::core::config::{Hotkey, InteractionSettings};
use crate::core::rich_text::RichText;
use crate::platform::clipboard::{
    capture_foreground_selection, capture_foreground_selection_with_hwnd,
};
use crate::platform::uia::UiaReader;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorPos, GetForegroundWindow,
    GetMessageW, GetWindowThreadProcessId, PeekMessageW, PostThreadMessageW, HWND_MESSAGE, MSG,
    PM_NOREMOVE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_HOTKEY, WM_QUIT,
};

const ID_SELECTION: i32 = 1;
const ID_SCREENSHOT: i32 = 2;
const ID_REPLACE: i32 = 3;
const ID_OCR_ONLY: i32 = 4;
const ID_SPOTLIGHT: i32 = 5;
const WM_HOTKEY_CMD: u32 = WM_APP + 10;
const CMD_TIMEOUT: Duration = Duration::from_secs(3);

/// Build the default Spotlight hotkey (`Ctrl + Alt + Space`).
pub fn default_spotlight_hotkey() -> Hotkey {
    crate::core::config::default_spotlight_hotkey()
}

/// Resolve the Win32 virtual-key code for `hk` (`A-Z`, `0-9`, `Space`, `F1-F24`).
pub fn hotkey_vk(hk: &Hotkey) -> u32 {
    hk.vk()
}

/// Parse a hotkey string (supporting bare single function keys `F1`–`F11`,
/// excluding reserved bare `F12`, plus `Space` and modifier-combined keys).
pub fn parse_hotkey_extended(value: &str) -> Result<Hotkey, String> {
    Hotkey::parse(value)
}

/// Construct a validated [`Hotkey`] from live Win32 keyboard state.
pub fn hotkey_from_live_key_extended(
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
    vk: u32,
) -> Option<Hotkey> {
    Hotkey::from_live_key(ctrl, alt, shift, win, vk)
}

/// Case- and modifier-order-insensitive equality check for two [`Hotkey`]s.
pub fn hotkeys_equal(a: &Hotkey, b: &Hotkey) -> bool {
    a.win32_modifiers() == b.win32_modifiers() && hotkey_vk(a) == hotkey_vk(b)
}

/// Identifies one of the global hotkey slots managed by [`HotkeyManager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeySlot {
    Selection,
    Screenshot,
    ReplaceSelection,
    OcrOnly,
    Spotlight,
}

impl HotkeySlot {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Selection => "划词快捷键翻译",
            Self::Screenshot => "截屏翻译",
            Self::ReplaceSelection => "选区译文替换",
            Self::OcrOnly => "截屏识字（仅复制）",
            Self::Spotlight => "聚光灯快译",
        }
    }
}

/// Combined binding configuration for the 4 legacy slots plus the optional 5th
/// Spotlight Quick Translation Bar slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyBindingSet {
    pub interaction: InteractionSettings,
    pub spotlight: Option<Hotkey>,
}

impl HotkeyBindingSet {
    /// Combine 4-slot [`InteractionSettings`] with an explicit 5th Spotlight shortcut.
    pub fn with_spotlight(interaction: InteractionSettings, spotlight: Hotkey) -> Self {
        Self {
            interaction,
            spotlight: Some(spotlight),
        }
    }

    /// Check whether any two configured slots in this binding set collide.
    pub fn has_duplicate_hotkeys(&self) -> bool {
        let mut all: Vec<&Hotkey> = vec![
            &self.interaction.selection,
            &self.interaction.screenshot,
            &self.interaction.replace_selection,
            &self.interaction.ocr_only,
        ];
        if let Some(ref sp) = self.spotlight {
            all.push(sp);
        }
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                if hotkeys_equal(all[i], all[j]) {
                    return true;
                }
            }
        }
        false
    }
}

/// Details about a single hotkey slot that failed to register due to a conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyConflict {
    pub slot: HotkeySlot,
    pub label: String,
}

/// Outcome of independently registering all configured global hotkey slots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotkeyRegistrationReport {
    pub registered: Vec<HotkeySlot>,
    pub conflicts: Vec<HotkeyConflict>,
}

impl HotkeyRegistrationReport {
    pub fn has_conflicts(&self) -> bool {
        !self.conflicts.is_empty()
    }

    pub fn conflict_summary(&self) -> Option<String> {
        if self.conflicts.is_empty() {
            return None;
        }
        let items: Vec<String> = self
            .conflicts
            .iter()
            .map(|c| format!("{}（{}）", c.slot.display_name(), c.label))
            .collect();
        Some(format!(
            "以下全局快捷键已被其他程序占用，请在设置中修改：{}",
            items.join("、")
        ))
    }
}

/// Extended global hotkey action enum covering all 5 slots, including [`HotkeyAction::Spotlight`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyAction {
    Selection { text: RichText, x: i32, y: i32 },
    SelectionError { message: String, x: i32, y: i32 },
    Screenshot,
    OcrOnly,
    ReplaceSelection { text: RichText, target_hwnd: isize, x: i32, y: i32 },
    ReplaceError { message: String, x: i32, y: i32 },
    Spotlight { x: i32, y: i32 },
}

enum HotkeyCmd {
    ReconfigureBindings {
        bindings: Box<HotkeyBindingSet>,
        reply: mpsc::Sender<HotkeyRegistrationReport>,
    },
    Suspend {
        reply: mpsc::Sender<()>,
    },
    Resume {
        reply: mpsc::Sender<HotkeyRegistrationReport>,
    },
}

type CmdQueue = Arc<Mutex<VecDeque<(u64, HotkeyCmd)>>>;

pub struct HotkeyManager {
    thread_id: u32,
    next_cmd_id: AtomicU64,
    pending_cmds: CmdQueue,
    last_report: Arc<Mutex<HotkeyRegistrationReport>>,
    suspended: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl HotkeyManager {
    /// Start the global hotkey thread with an optional 5th Spotlight slot and receive
    /// unified [`HotkeyAction`] callbacks (including [`HotkeyAction::Spotlight`]).
    pub fn start_with_spotlight<F>(
        settings: InteractionSettings,
        spotlight: Option<Hotkey>,
        on_action: F,
    ) -> Result<(Self, HotkeyRegistrationReport), String>
    where
        F: Fn(HotkeyAction) + Send + 'static,
    {
        Self::start_with_bindings(
            HotkeyBindingSet {
                interaction: settings,
                spotlight,
            },
            on_action,
        )
    }

    /// Start the global hotkey thread from a [`HotkeyBindingSet`] (4 or 5 independent slots).
    pub fn start_with_bindings<F>(
        bindings: HotkeyBindingSet,
        on_action: F,
    ) -> Result<(Self, HotkeyRegistrationReport), String>
    where
        F: Fn(HotkeyAction) + Send + 'static,
    {
        let (ready_tx, ready_rx) =
            mpsc::channel::<Result<(u32, HotkeyRegistrationReport), String>>();
        let pending_cmds: CmdQueue = Arc::new(Mutex::new(VecDeque::new()));
        let pending_bg = Arc::clone(&pending_cmds);
        let last_report = Arc::new(Mutex::new(HotkeyRegistrationReport::default()));
        let report_bg = Arc::clone(&last_report);
        let suspended = Arc::new(AtomicBool::new(false));
        let suspended_bg = Arc::clone(&suspended);

        let worker = thread::Builder::new()
            .name("win32-hotkeys".into())
            .spawn(move || unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                let tid = GetCurrentThreadId();
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("Message"),
                    w!("BluefeatherHotkeys"),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    None,
                    hinst,
                    None,
                )
                .unwrap_or_default();

                let mut active = bindings;
                let initial_report = register_independent(hwnd, &active);
                *report_bg.lock().unwrap_or_else(|e| e.into_inner()) = initial_report.clone();
                let _ = ready_tx.send(Ok((tid, initial_report)));
                let mut uia_reader: Option<UiaReader> = None;
                let mut uia_init_attempted = false;

                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    if msg.message == WM_HOTKEY {
                        if suspended_bg.load(Ordering::Acquire) {
                            continue;
                        }
                        match msg.wParam.0 as i32 {
                            ID_SELECTION => {
                                let mut pt = POINT::default();
                                let _ = GetCursorPos(&mut pt);
                                let fg = GetForegroundWindow();
                                let mut fg_pid = 0u32;
                                if !fg.0.is_null() {
                                    GetWindowThreadProcessId(fg, Some(&mut fg_pid));
                                }
                                // UIA focus-first fast path (2-5ms, zero clipboard touch, works in
                                // Windows Terminal without sending Ctrl+C SIGINT).
                                let mut handled_by_uia = false;
                                if !fg.0.is_null() && fg_pid != std::process::id() {
                                    if !uia_init_attempted {
                                        uia_init_attempted = true;
                                        uia_reader = UiaReader::new().ok();
                                    }
                                    if let Some(ref reader) = uia_reader {
                                        let outcome =
                                            reader.read_focused_selection(fg.0 as isize, true, None);
                                        if outcome.is_password {
                                            on_action(HotkeyAction::SelectionError {
                                                message: "当前焦点位于密码输入框，为保护隐私已跳过读取。"
                                                    .into(),
                                                x: pt.x,
                                                y: pt.y,
                                            });
                                            handled_by_uia = true;
                                        } else if let Some(text) = outcome.text {
                                            on_action(HotkeyAction::Selection {
                                                text,
                                                x: pt.x,
                                                y: pt.y,
                                            });
                                            handled_by_uia = true;
                                        }
                                    }
                                }
                                if !handled_by_uia {
                                    match capture_foreground_selection(hwnd) {
                                        Ok(text) => on_action(HotkeyAction::Selection {
                                            text,
                                            x: pt.x,
                                            y: pt.y,
                                        }),
                                        Err(message) => on_action(HotkeyAction::SelectionError {
                                            message,
                                            x: pt.x,
                                            y: pt.y,
                                        }),
                                    }
                                }
                            }
                            ID_SCREENSHOT => {
                                on_action(HotkeyAction::Screenshot);
                            }
                            ID_OCR_ONLY => {
                                on_action(HotkeyAction::OcrOnly);
                            }
                            ID_REPLACE => {
                                let mut pt = POINT::default();
                                let _ = GetCursorPos(&mut pt);
                                let fg = GetForegroundWindow();
                                let mut fg_pid = 0u32;
                                if !fg.0.is_null() {
                                    GetWindowThreadProcessId(fg, Some(&mut fg_pid));
                                }
                                let mut handled_by_uia = false;
                                if !fg.0.is_null() && fg_pid != std::process::id() {
                                    if !uia_init_attempted {
                                        uia_init_attempted = true;
                                        uia_reader = UiaReader::new().ok();
                                    }
                                    if let Some(ref reader) = uia_reader {
                                        let outcome = reader.read_focused_selection(
                                            fg.0 as isize,
                                            false,
                                            None,
                                        );
                                        if outcome.is_password {
                                            on_action(HotkeyAction::ReplaceError {
                                                message: "当前焦点位于密码输入框，为保护隐私已跳过替换。"
                                                    .into(),
                                                x: pt.x,
                                                y: pt.y,
                                            });
                                            handled_by_uia = true;
                                        } else if let Some(text) = outcome.text {
                                            on_action(HotkeyAction::ReplaceSelection {
                                                text,
                                                target_hwnd: fg.0 as isize,
                                                x: pt.x,
                                                y: pt.y,
                                            });
                                            handled_by_uia = true;
                                        }
                                    }
                                }
                                if !handled_by_uia {
                                    match capture_foreground_selection_with_hwnd(hwnd) {
                                        Ok((text, target_hwnd)) => {
                                            on_action(HotkeyAction::ReplaceSelection {
                                                text,
                                                target_hwnd: target_hwnd.0 as isize,
                                                x: pt.x,
                                                y: pt.y,
                                            })
                                        }
                                        Err(message) => on_action(HotkeyAction::ReplaceError {
                                            message,
                                            x: pt.x,
                                            y: pt.y,
                                        }),
                                    }
                                }
                            }
                            ID_SPOTLIGHT => {
                                let mut pt = POINT::default();
                                let _ = GetCursorPos(&mut pt);
                                on_action(HotkeyAction::Spotlight { x: pt.x, y: pt.y });
                            }
                            _ => {}
                        }
                    } else if msg.message == WM_HOTKEY_CMD {
                        loop {
                            let next_cmd = {
                                let mut q = pending_bg.lock().unwrap_or_else(|e| e.into_inner());
                                q.pop_front()
                            };
                            let Some((_, cmd)) = next_cmd else {
                                break;
                            };
                            match cmd {
                                HotkeyCmd::ReconfigureBindings { bindings, reply } => {
                                    active = *bindings;
                                    let report = if suspended_bg.load(Ordering::Acquire) {
                                        unregister_all(hwnd);
                                        HotkeyRegistrationReport::default()
                                    } else {
                                        unregister_all(hwnd);
                                        let r = register_independent(hwnd, &active);
                                        *report_bg.lock().unwrap_or_else(|e| e.into_inner()) =
                                            r.clone();
                                        r
                                    };
                                    let _ = reply.send(report);
                                }
                                HotkeyCmd::Suspend { reply } => {
                                    suspended_bg.store(true, Ordering::Release);
                                    unregister_all(hwnd);
                                    let _ = reply.send(());
                                }
                                HotkeyCmd::Resume { reply } => {
                                    suspended_bg.store(false, Ordering::Release);
                                    unregister_all(hwnd);
                                    let report = register_independent(hwnd, &active);
                                    *report_bg.lock().unwrap_or_else(|e| e.into_inner()) =
                                        report.clone();
                                    let _ = reply.send(report);
                                }
                            }
                        }
                    } else {
                        DispatchMessageW(&msg);
                    }
                }

                unregister_all(hwnd);
                if !hwnd.0.is_null() {
                    let _ = DestroyWindow(hwnd);
                }
            })
            .map_err(|_| "无法启动快捷键监听线程。".to_string())?;

        let (thread_id, report) = ready_rx
            .recv_timeout(CMD_TIMEOUT)
            .map_err(|_| "快捷键监听初始化超时。".to_string())??;
        let mgr = Self {
            thread_id,
            next_cmd_id: AtomicU64::new(1),
            pending_cmds,
            last_report,
            suspended,
            worker: Some(worker),
        };
        Ok((mgr, report))
    }

    fn send_cmd<R>(
        &self,
        build: impl FnOnce(mpsc::Sender<R>) -> HotkeyCmd,
        timeout_err: &str,
    ) -> Result<R, String> {
        if self.thread_id == 0 {
            return Err("快捷键监听线程未运行。".into());
        }
        let (tx, rx) = mpsc::channel();
        let cmd_id = self.next_cmd_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut q = self.pending_cmds.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back((cmd_id, build(tx)));
        }
        let posted = unsafe { PostThreadMessageW(self.thread_id, WM_HOTKEY_CMD, WPARAM(0), LPARAM(0)) };
        if posted.is_err() {
            // Immediately drop our queued sender so nothing lingers if the worker died.
            self.drop_pending_cmd(cmd_id);
            return Err("快捷键监听线程已停止，无法更新快捷键。".into());
        }
        match rx.recv_timeout(CMD_TIMEOUT) {
            Ok(val) => Ok(val),
            Err(_) => {
                self.drop_pending_cmd(cmd_id);
                Err(timeout_err.into())
            }
        }
    }

    fn drop_pending_cmd(&self, cmd_id: u64) {
        let mut q = self.pending_cmds.lock().unwrap_or_else(|e| e.into_inner());
        q.retain(|(id, _)| *id != cmd_id);
    }

    /// Return the most recent independent hotkey registration report.
    pub fn last_report(&self) -> HotkeyRegistrationReport {
        self.last_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Convenience helper returning any currently conflicted hotkey slots.
    pub fn conflicts(&self) -> Vec<HotkeyConflict> {
        self.last_report().conflicts
    }

    /// Whether global hotkeys are currently suspended (e.g. while recording new shortcuts).
    pub fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::Acquire)
    }

    /// Re-register all 5 hotkeys (4 legacy + optional Spotlight) independently and
    /// return the detailed conflict report.
    pub fn reconfigure_with_spotlight(
        &self,
        settings: InteractionSettings,
        spotlight: Option<Hotkey>,
    ) -> Result<HotkeyRegistrationReport, String> {
        self.reconfigure_bindings(HotkeyBindingSet {
            interaction: settings,
            spotlight,
        })
    }

    /// Re-register from a [`HotkeyBindingSet`] independently and return the detailed conflict report.
    pub fn reconfigure_bindings(
        &self,
        bindings: HotkeyBindingSet,
    ) -> Result<HotkeyRegistrationReport, String> {
        self.send_cmd(
            |reply| HotkeyCmd::ReconfigureBindings {
                bindings: Box::new(bindings),
                reply,
            },
            "更新快捷键超时。",
        )
    }

    /// Temporarily unregister all global hotkeys (e.g. while a Settings hotkey recorder is open).
    pub fn suspend(&self) -> Result<(), String> {
        self.send_cmd(|reply| HotkeyCmd::Suspend { reply }, "暂停快捷键超时。")
    }

    /// Re-register all configured global hotkeys after [`Self::suspend`].
    pub fn resume(&self) -> Result<HotkeyRegistrationReport, String> {
        self.send_cmd(|reply| HotkeyCmd::Resume { reply }, "恢复快捷键超时。")
    }
}

unsafe fn unregister_all(hwnd: HWND) {
    for id in [
        ID_SELECTION,
        ID_SCREENSHOT,
        ID_REPLACE,
        ID_OCR_ONLY,
        ID_SPOTLIGHT,
    ] {
        let _ = UnregisterHotKey(hwnd, id);
    }
}

fn register_bindings_with<F>(
    bindings: &HotkeyBindingSet,
    mut register_one: F,
) -> HotkeyRegistrationReport
where
    F: FnMut(i32, &Hotkey) -> bool,
{
    let s = &bindings.interaction;
    let mut entries: Vec<(i32, HotkeySlot, &Hotkey)> = Vec::with_capacity(5);
    entries.push((ID_SELECTION, HotkeySlot::Selection, &s.selection));
    entries.push((ID_SCREENSHOT, HotkeySlot::Screenshot, &s.screenshot));
    entries.push((ID_REPLACE, HotkeySlot::ReplaceSelection, &s.replace_selection));
    entries.push((ID_OCR_ONLY, HotkeySlot::OcrOnly, &s.ocr_only));
    if let Some(ref sp) = bindings.spotlight {
        entries.push((ID_SPOTLIGHT, HotkeySlot::Spotlight, sp));
    }

    let mut report = HotkeyRegistrationReport::default();
    for (id, slot, hk) in entries {
        if register_one(id, hk) {
            report.registered.push(slot);
        } else {
            report.conflicts.push(HotkeyConflict {
                slot,
                label: hk.label(),
            });
        }
    }
    report
}

#[cfg(test)]
fn register_entries_with<F>(
    s: &InteractionSettings,
    register_one: F,
) -> HotkeyRegistrationReport
where
    F: FnMut(i32, &Hotkey) -> bool,
{
    register_bindings_with(
        &HotkeyBindingSet {
            interaction: s.clone(),
            spotlight: None,
        },
        register_one,
    )
}

unsafe fn register_independent(hwnd: HWND, bindings: &HotkeyBindingSet) -> HotkeyRegistrationReport {
    register_bindings_with(bindings, |id, hk| {
        RegisterHotKey(
            hwnd,
            id,
            HOT_KEY_MODIFIERS(hk.win32_modifiers()),
            hotkey_vk(hk),
        )
        .is_ok()
    })
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_SPACE;

    #[test]
    fn independent_registration_keeps_non_conflicting_slots_and_reports_conflicts() {
        let settings = InteractionSettings::default();
        // Simulate 1 conflicting slot (ID_OCR_ONLY) while the other 3 succeed.
        let report = register_entries_with(&settings, |id, _hk| id != ID_OCR_ONLY);
        assert_eq!(
            report.registered,
            vec![
                HotkeySlot::Selection,
                HotkeySlot::Screenshot,
                HotkeySlot::ReplaceSelection,
            ]
        );
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(report.conflicts[0].slot, HotkeySlot::OcrOnly);
        assert_eq!(report.conflicts[0].label, settings.ocr_only.label());
        assert!(report.has_conflicts());
        let summary = report.conflict_summary().expect("expected conflict summary");
        assert!(summary.contains("截屏识字"));
        assert!(summary.contains(&settings.ocr_only.label()));

        // Even when all 4 conflict, report captures all 4 without panicking.
        let all_fail = register_entries_with(&settings, |_, _| false);
        assert!(all_fail.registered.is_empty());
        assert_eq!(all_fail.conflicts.len(), 4);
        assert!(all_fail.has_conflicts());

        // When all 4 succeed, no conflicts reported.
        let all_ok = register_entries_with(&settings, |_, _| true);
        assert_eq!(all_ok.registered.len(), 4);
        assert!(!all_ok.has_conflicts());
        assert_eq!(all_ok.conflict_summary(), None);
    }

    #[test]
    fn reconfigure_and_suspend_never_deadlock_when_worker_is_dead() {
        // Construct a manager pointing at a non-existent thread ID (no live worker).
        let dead = HotkeyManager {
            thread_id: u32::MAX - 7,
            next_cmd_id: AtomicU64::new(1),
            pending_cmds: Arc::new(Mutex::new(VecDeque::new())),
            last_report: Arc::new(Mutex::new(HotkeyRegistrationReport::default())),
            suspended: Arc::new(AtomicBool::new(false)),
            worker: None,
        };
        let start = Instant::now();
        let err = dead
            .reconfigure_with_spotlight(InteractionSettings::default(), None)
            .expect_err("dead worker must return Err");
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(!err.is_empty());
        // Queued command (and its Sender) must have been cleaned up immediately.
        assert!(dead.pending_cmds.lock().unwrap().is_empty());

        assert!(dead.suspend().is_err());
        assert!(dead.resume().is_err());
        assert!(dead.pending_cmds.lock().unwrap().is_empty());
    }

    #[test]
    fn hotkey_manager_start_suspend_resume_and_reconfigure_roundtrip() {
        // Use obscure F20-F23 + Ctrl+Alt+Shift combinations so tests never clash with desktop apps.
        let mut settings = InteractionSettings::default();
        let mods = vec!["Ctrl".into(), "Alt".into(), "Shift".into()];
        settings.selection = Hotkey {
            modifiers: mods.clone(),
            key: "F20".into(),
        };
        settings.screenshot = Hotkey {
            modifiers: mods.clone(),
            key: "F21".into(),
        };
        settings.replace_selection = Hotkey {
            modifiers: mods.clone(),
            key: "F22".into(),
        };
        settings.ocr_only = Hotkey {
            modifiers: mods.clone(),
            key: "F23".into(),
        };

        let (mgr, initial) = HotkeyManager::start_with_spotlight(settings.clone(), None, |_| {})
            .expect("hotkey manager should start cleanly");
        assert_eq!(initial.registered.len() + initial.conflicts.len(), 4);
        assert!(!mgr.is_suspended());

        mgr.suspend().expect("suspend should succeed");
        assert!(mgr.is_suspended());

        let resumed = mgr.resume().expect("resume should succeed");
        assert!(!mgr.is_suspended());
        assert_eq!(resumed.registered.len() + resumed.conflicts.len(), 4);

        let reconf = mgr
            .reconfigure_with_spotlight(settings, None)
            .expect("reconfigure_with_spotlight should succeed");
        assert_eq!(reconf.registered.len() + reconf.conflicts.len(), 4);
        assert_eq!(mgr.last_report(), reconf);
    }

    #[test]
    fn default_spotlight_hotkey_space_vk_parsing_and_five_slot_conflict_isolation() {
        let def = default_spotlight_hotkey();
        let parsed = parse_hotkey_extended("Ctrl+Alt+Space").expect("parse default");
        assert_eq!(def, parsed);
        assert_eq!(parsed.label(), "Ctrl + Alt + Space");
        assert_eq!(hotkey_vk(&parsed), VK_SPACE.0 as u32);
        assert_eq!(
            hotkey_from_live_key_extended(true, true, false, false, VK_SPACE.0 as u32),
            Some(def.clone())
        );
        // Bare Space or Shift+Space without Ctrl/Alt/Win is rejected
        assert!(hotkey_from_live_key_extended(false, false, false, false, VK_SPACE.0 as u32).is_none());
        assert!(hotkey_from_live_key_extended(false, false, true, false, VK_SPACE.0 as u32).is_none());
        assert!(parse_hotkey_extended("Space").is_err());
        assert!(parse_hotkey_extended("Shift+Space").is_err());

        // 5-slot duplicate detection catches Spotlight colliding with another slot
        let mut bindings =
            HotkeyBindingSet::with_spotlight(InteractionSettings::default(), default_spotlight_hotkey());
        assert!(!bindings.has_duplicate_hotkeys());
        bindings.spotlight = Some(bindings.interaction.selection.clone());
        assert!(bindings.has_duplicate_hotkeys());

        // Conflict on Spotlight slot never disables the other 4 slots
        let bindings_ok =
            HotkeyBindingSet::with_spotlight(InteractionSettings::default(), default_spotlight_hotkey());
        let report = register_bindings_with(&bindings_ok, |id, _hk| id != ID_SPOTLIGHT);
        assert_eq!(report.registered.len(), 4);
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(report.conflicts[0].slot, HotkeySlot::Spotlight);
        assert_eq!(report.conflicts[0].label, "Ctrl + Alt + Space");
        let summary = report.conflict_summary().expect("conflict summary");
        assert!(summary.contains("聚光灯快译"));
        assert!(summary.contains("Ctrl + Alt + Space"));
    }
}
