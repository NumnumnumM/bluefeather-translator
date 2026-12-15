//! On-demand Win32 low-level keyboard hook (`WH_KEYBOARD_LL`) for double-tap
//! modifier triggers (`Alt × 2`, `Ctrl × 2`, `Shift × 2`).
//!
//! When configured to [`DoubleTapModifier::None`], **zero** OS hook or worker
//! thread is created. Calling [`DoubleTapHook::set_modifier`] dynamically
//! starts or stops the hook thread on demand.

use crate::platform::mouse_hook::mouse_activity_seq;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_RCONTROL, VK_RMENU, VK_RSHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE, WH_KEYBOARD_LL,
    WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// Maximum duration (ms) a single modifier tap may be held down.
pub const MAX_HOLD_MS: u64 = 240;
/// Maximum interval (ms) between `Up1` and `Down2`.
pub const MAX_GAP_MS: u64 = 300;
/// Cooldown (ms) after firing to prevent triple-tap double-triggers.
pub const COOLDOWN_MS: u64 = 450;

/// Modifier key selected for double-tap quick triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DoubleTapModifier {
    #[default]
    None,
    Alt,
    Ctrl,
    Shift,
}

impl DoubleTapModifier {
    /// Parse a persisted config code (`"none"`, `"alt"`, `"ctrl"`, `"shift"`).
    pub fn from_code(code: &str) -> Self {
        match code.trim().to_ascii_lowercase().as_str() {
            "alt" => Self::Alt,
            "ctrl" => Self::Ctrl,
            "shift" => Self::Shift,
            _ => Self::None,
        }
    }

    /// Canonical config code string.
    pub fn code(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Alt => "alt",
            Self::Ctrl => "ctrl",
            Self::Shift => "shift",
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Alt => 1,
            Self::Ctrl => 2,
            Self::Shift => 3,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Alt,
            2 => Self::Ctrl,
            3 => Self::Shift,
            _ => Self::None,
        }
    }

    /// Returns `true` if `vk` is the Left or Right variant of this modifier.
    pub fn matches_vk(self, vk: u32) -> bool {
        match self {
            Self::None => false,
            Self::Alt => vk == VK_LMENU.0 as u32 || vk == VK_RMENU.0 as u32,
            Self::Ctrl => vk == VK_LCONTROL.0 as u32 || vk == VK_RCONTROL.0 as u32,
            Self::Shift => vk == VK_LSHIFT.0 as u32 || vk == VK_RSHIFT.0 as u32,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapState {
    Idle,
    Down1 {
        vk: u32,
        down_ms: u64,
        mouse_seq: u64,
    },
    Up1 {
        up_ms: u64,
        mouse_seq: u64,
    },
    Down2 {
        vk: u32,
        down_ms: u64,
        mouse_seq: u64,
    },
    /// Key-repeat was observed while the modifier remained physically held;
    /// ignore further repeat downs until the modifier is released.
    HeldDirty,
}

/// Pure, deterministic state machine for double-tap modifier detection.
///
/// Enforces strict `Down1 -> Up1 (<= 240ms) -> Down2 (gap <= 300ms) -> Up2 (<= 240ms)`
/// timing, immediately cancelling on any intervening non-target key press,
/// mouse activity (`mouse_seq` delta), or held key-repeat, with a `450ms`
/// post-fire cooldown against triple-tap bursts.
#[derive(Debug, Clone)]
pub struct DoubleTapStateMachine {
    modifier: DoubleTapModifier,
    state: TapState,
    last_fire_ms: Option<u64>,
}

impl DoubleTapStateMachine {
    pub fn new(modifier: DoubleTapModifier) -> Self {
        Self {
            modifier,
            state: TapState::Idle,
            last_fire_ms: None,
        }
    }

    pub fn modifier(&self) -> DoubleTapModifier {
        self.modifier
    }

    pub fn set_modifier(&mut self, modifier: DoubleTapModifier) {
        if self.modifier != modifier {
            self.modifier = modifier;
            self.state = TapState::Idle;
            self.last_fire_ms = None;
        }
    }

    pub fn reset(&mut self) {
        self.state = TapState::Idle;
    }

    /// Feed a key event `(vk, is_down)` observed at monotonic timestamp `now_ms`
    /// with global mouse activity sequence `mouse_seq`.
    ///
    /// Returns `true` on the exact `Up2` event that completes a valid double-tap.
    pub fn on_key_event(&mut self, vk: u32, is_down: bool, now_ms: u64, mouse_seq: u64) -> bool {
        if self.modifier == DoubleTapModifier::None {
            self.state = TapState::Idle;
            return false;
        }

        if !self.modifier.matches_vk(vk) {
            if is_down {
                self.state = TapState::Idle;
            }
            return false;
        }

        let in_cooldown = self
            .last_fire_ms
            .is_some_and(|t| now_ms.saturating_sub(t) < COOLDOWN_MS);

        match (self.state, is_down) {
            (TapState::Idle, true) => {
                if !in_cooldown {
                    self.state = TapState::Down1 {
                        vk,
                        down_ms: now_ms,
                        mouse_seq,
                    };
                }
                false
            }
            (TapState::Idle, false) => false,

            (TapState::Down1 { .. }, true) => {
                // Held key-repeat or chorded L+R modifier cancels the sequence until release.
                self.state = TapState::HeldDirty;
                false
            }
            (
                TapState::Down1 {
                    vk: down_vk,
                    down_ms,
                    mouse_seq: start_seq,
                },
                false,
            ) => {
                if vk == down_vk
                    && mouse_seq == start_seq
                    && now_ms.saturating_sub(down_ms) <= MAX_HOLD_MS
                {
                    self.state = TapState::Up1 {
                        up_ms: now_ms,
                        mouse_seq,
                    };
                } else {
                    self.state = TapState::Idle;
                }
                false
            }

            (
                TapState::Up1 {
                    up_ms,
                    mouse_seq: up_seq,
                },
                true,
            ) => {
                if in_cooldown {
                    self.state = TapState::Idle;
                    return false;
                }
                if mouse_seq == up_seq && now_ms.saturating_sub(up_ms) <= MAX_GAP_MS {
                    self.state = TapState::Down2 {
                        vk,
                        down_ms: now_ms,
                        mouse_seq,
                    };
                } else {
                    // Gap expired or mouse activity intervened: start a fresh Tap 1.
                    self.state = TapState::Down1 {
                        vk,
                        down_ms: now_ms,
                        mouse_seq,
                    };
                }
                false
            }
            (TapState::Up1 { .. }, false) => {
                self.state = TapState::Idle;
                false
            }

            (TapState::Down2 { .. }, true) => {
                // Held key-repeat on tap 2 cancels until release.
                self.state = TapState::HeldDirty;
                false
            }
            (
                TapState::Down2 {
                    vk: down_vk,
                    down_ms,
                    mouse_seq: start_seq,
                },
                false,
            ) => {
                self.state = TapState::Idle;
                if !in_cooldown
                    && vk == down_vk
                    && mouse_seq == start_seq
                    && now_ms.saturating_sub(down_ms) <= MAX_HOLD_MS
                {
                    self.last_fire_ms = Some(now_ms);
                    true
                } else {
                    false
                }
            }

            (TapState::HeldDirty, true) => false,
            (TapState::HeldDirty, false) => {
                self.state = TapState::Idle;
                false
            }
        }
    }
}

fn monotonic_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

struct KbdHookContext {
    desired_modifier: Arc<AtomicU8>,
    shutting_down: Arc<AtomicBool>,
    machine: DoubleTapStateMachine,
    callback: Arc<dyn Fn() + Send + Sync>,
}

thread_local! {
    static KBD_HOOK_CTX: RefCell<Option<KbdHookContext>> = const { RefCell::new(None) };
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == 0 {
        let msg = wparam.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if is_down || is_up {
            let kb = *(lparam.0 as *const KBDLLHOOKSTRUCT);
            if (kb.flags.0 & LLKHF_INJECTED.0) == 0 {
                let vk = kb.vkCode;
                let now_ms = monotonic_ms();
                let mouse_seq = mouse_activity_seq();
                let mut pending_cb: Option<Arc<dyn Fn() + Send + Sync>> = None;

                KBD_HOOK_CTX.with(|cell| {
                    let Ok(mut borrow) = cell.try_borrow_mut() else {
                        return;
                    };
                    let Some(ctx) = borrow.as_mut() else {
                        return;
                    };
                    if ctx.shutting_down.load(Ordering::Acquire) {
                        return;
                    }
                    let desired =
                        DoubleTapModifier::from_u8(ctx.desired_modifier.load(Ordering::Acquire));
                    if ctx.machine.modifier() != desired {
                        ctx.machine.set_modifier(desired);
                    }
                    if ctx.machine.on_key_event(vk, is_down, now_ms, mouse_seq) {
                        pending_cb = Some(Arc::clone(&ctx.callback));
                    }
                });

                if let Some(cb) = pending_cb {
                    // Never invoke Explorer RPC (`SHQueryUserNotificationState`) inside
                    // `WH_KEYBOARD_LL` (risks `LowLevelHooksTimeout` unhooking); fullscreen
                    // suppression is handled on the UI thread after dispatch.
                    cb();
                }
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

struct HookWorker {
    thread_id: u32,
    shutting_down: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HookWorker {
    fn stop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// On-demand global double-tap modifier hook.
///
/// Installs **zero** `WH_KEYBOARD_LL` hook when `modifier == DoubleTapModifier::None`.
/// Dynamically starts or tears down the hook worker thread on [`Self::set_modifier`].
pub struct DoubleTapHook {
    desired_modifier: Arc<AtomicU8>,
    callback: Arc<dyn Fn() + Send + Sync>,
    worker: Mutex<Option<HookWorker>>,
}

impl DoubleTapHook {
    /// Create a new double-tap hook controller. If `modifier == DoubleTapModifier::None`,
    /// no OS keyboard hook or background thread is created.
    pub fn new<F>(modifier: DoubleTapModifier, on_trigger: F) -> Result<Self, String>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let hook = Self {
            desired_modifier: Arc::new(AtomicU8::new(modifier.to_u8())),
            callback: Arc::new(on_trigger),
            worker: Mutex::new(None),
        };
        if modifier != DoubleTapModifier::None {
            hook.set_modifier(modifier)?;
        }
        Ok(hook)
    }

    /// Return the currently configured modifier.
    pub fn modifier(&self) -> DoubleTapModifier {
        DoubleTapModifier::from_u8(self.desired_modifier.load(Ordering::Acquire))
    }

    /// Returns `true` iff a live `WH_KEYBOARD_LL` worker thread is currently active.
    pub fn is_hook_active(&self) -> bool {
        self.worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Dynamically switch the watched modifier.
    ///
    /// - Switching to [`DoubleTapModifier::None`] tears down the hook thread immediately.
    /// - Switching from `None` to an active modifier spawns the hook thread on demand.
    /// - Switching between two active modifiers reuses the existing hook thread and resets state.
    pub fn set_modifier(&self, modifier: DoubleTapModifier) -> Result<(), String> {
        let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        let prev = DoubleTapModifier::from_u8(self.desired_modifier.load(Ordering::Acquire));
        if modifier == DoubleTapModifier::None {
            self.desired_modifier
                .store(DoubleTapModifier::None.to_u8(), Ordering::Release);
            if let Some(mut w) = guard.take() {
                w.stop();
            }
            return Ok(());
        }
        if guard.is_some() {
            self.desired_modifier
                .store(modifier.to_u8(), Ordering::Release);
            return Ok(());
        }

        self.desired_modifier
            .store(modifier.to_u8(), Ordering::Release);
        let desired_bg = Arc::clone(&self.desired_modifier);
        let callback_bg = Arc::clone(&self.callback);
        let shutting_down = Arc::new(AtomicBool::new(false));
        let shutting_down_bg = Arc::clone(&shutting_down);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();

        let handle = match thread::Builder::new()
            .name("win32-double-tap".into())
            .spawn(move || unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                let tid = GetCurrentThreadId();

                KBD_HOOK_CTX.with(|cell| {
                    if let Ok(mut g) = cell.try_borrow_mut() {
                        *g = Some(KbdHookContext {
                            desired_modifier: desired_bg,
                            shutting_down: shutting_down_bg,
                            machine: DoubleTapStateMachine::new(modifier),
                            callback: callback_bg,
                        });
                    }
                });

                let hmod = GetModuleHandleW(None).unwrap_or_default();
                let hook =
                    match SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hmod, 0)
                    {
                        Ok(h) => h,
                        Err(_) => {
                            KBD_HOOK_CTX.with(|cell| {
                                if let Ok(mut g) = cell.try_borrow_mut() {
                                    *g = None;
                                }
                            });
                            let _ = ready_tx.send(Err("双击修饰键监听启动失败。".into()));
                            return;
                        }
                    };
                let _ = ready_tx.send(Ok(tid));

                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {}

                let _ = UnhookWindowsHookEx(hook);
                KBD_HOOK_CTX.with(|cell| {
                    if let Ok(mut g) = cell.try_borrow_mut() {
                        *g = None;
                    }
                });
            }) {
            Ok(h) => h,
            Err(_) => {
                self.desired_modifier
                    .store(prev.to_u8(), Ordering::Release);
                return Err("无法启动双击修饰键监听线程。".to_string());
            }
        };

        let thread_id = match ready_rx.recv() {
            Ok(Ok(tid)) => tid,
            Ok(Err(e)) => {
                let _ = handle.join();
                self.desired_modifier
                    .store(prev.to_u8(), Ordering::Release);
                return Err(e);
            }
            Err(_) => {
                let _ = handle.join();
                self.desired_modifier
                    .store(prev.to_u8(), Ordering::Release);
                return Err("双击修饰键监听启动超时。".to_string());
            }
        };
        *guard = Some(HookWorker {
            thread_id,
            shutting_down,
            handle: Some(handle),
        });
        Ok(())
    }
}

impl Drop for DoubleTapHook {
    fn drop(&mut self) {
        self.desired_modifier
            .store(DoubleTapModifier::None.to_u8(), Ordering::Release);
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut w) = worker {
            w.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_level_keyboard_proc_is_reentrancy_safe() {
        KBD_HOOK_CTX.with(|cell| {
            let _guard = cell.borrow_mut();
            let kb = KBDLLHOOKSTRUCT::default();
            unsafe {
                let _ = low_level_keyboard_proc(
                    0,
                    WPARAM(WM_KEYDOWN as usize),
                    LPARAM(&kb as *const KBDLLHOOKSTRUCT as isize),
                );
            }
        });
    }
}
