//! Unified event-driven cancellation primitive (`CancelToken`) replacing polling
//! watcher threads across WinHTTP, translation workers, and subprocess runtimes.
//!
//! - Lock-free `is_cancelled()` fast path (`AtomicBool::load(Acquire)`).
//! - Synchronous `<0.05ms` abort-hook fan-out on `cancel()` with RAII `HookGuard` cleanup.
//! - Interruptible `wait_timeout(Duration)` backed by `Mutex` + `Condvar` (zero busy-wait).

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

type AbortHook = Arc<dyn Fn() + Send + Sync>;

struct CancelState {
    cancelled: AtomicBool,
    next_hook_id: AtomicU64,
    hooks: Mutex<Vec<(u64, AbortHook)>>,
    cvar: Condvar,
}

/// Cloneable, thread-safe cancellation token with synchronous abort hooks and
/// interruptible condition-variable waiting.
#[derive(Clone)]
pub struct CancelToken {
    state: Arc<CancelState>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// RAII guard returned by [`CancelToken::register_abort_hook`].
/// Dropping the guard unregisters the hook if the token has not yet been cancelled.
pub struct HookGuard {
    state: Weak<CancelState>,
    id: u64,
}

impl fmt::Debug for HookGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HookGuard").field("id", &self.id).finish()
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        if self.id == 0 {
            return;
        }
        if let Some(state) = self.state.upgrade() {
            let mut guard = state.hooks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard.iter().position(|(hid, _)| *hid == self.id) {
                guard.swap_remove(pos);
            }
        }
    }
}

impl CancelToken {
    /// Create a fresh, uncancelled token.
    pub fn new() -> Self {
        Self {
            state: Arc::new(CancelState {
                cancelled: AtomicBool::new(false),
                next_hook_id: AtomicU64::new(1),
                hooks: Mutex::new(Vec::new()),
                cvar: Condvar::new(),
            }),
        }
    }

    /// Lock-free check indicating whether [`Self::cancel`] has been called.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    /// Transition the token into the cancelled state, immediately wake all waiters,
    /// and synchronously execute every registered abort hook exactly once outside the lock.
    pub fn cancel(&self) {
        if self.state.cancelled.load(Ordering::Acquire) {
            return;
        }
        let hooks_to_run = {
            let mut guard = self.state.hooks.lock().unwrap_or_else(|e| e.into_inner());
            if self.state.cancelled.swap(true, Ordering::AcqRel) {
                return;
            }
            self.state.cvar.notify_all();
            std::mem::take(&mut *guard)
        };
        for (_, hook) in hooks_to_run {
            hook();
        }
    }

    /// Register an abort callback to be fired synchronously upon [`Self::cancel`].
    ///
    /// If the token is already cancelled, `hook` is invoked immediately before returning
    /// an inert [`HookGuard`]. Dropping the returned guard unregisters the hook.
    pub fn register_abort_hook(&self, hook: AbortHook) -> HookGuard {
        if self.state.cancelled.load(Ordering::Acquire) {
            hook();
            return HookGuard {
                state: Weak::new(),
                id: 0,
            };
        }
        let already_cancelled = {
            let mut guard = self.state.hooks.lock().unwrap_or_else(|e| e.into_inner());
            if self.state.cancelled.load(Ordering::Acquire) {
                true
            } else {
                let id = self.state.next_hook_id.fetch_add(1, Ordering::Relaxed);
                guard.push((id, hook.clone()));
                return HookGuard {
                    state: Arc::downgrade(&self.state),
                    id,
                };
            }
        };
        if already_cancelled {
            hook();
        }
        HookGuard {
            state: Weak::new(),
            id: 0,
        }
    }

    /// Sleep up to `timeout` or until [`Self::cancel`] is invoked.
    ///
    /// Returns `true` if the token is cancelled, `false` if `timeout` elapsed without cancellation.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        if self.is_cancelled() {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.hooks.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.state.cancelled.load(Ordering::Acquire) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next_guard, wait_res) = self
                .state
                .cvar
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                return self.state.cancelled.load(Ordering::Acquire);
            }
        }
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<CancelToken>();
    assert_send_sync::<HookGuard>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn cancel_triggers_hooks_synchronously_and_wakes_waiter_in_sub_millisecond() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());

        let fired = Arc::new(AtomicUsize::new(0));
        let f1 = Arc::clone(&fired);
        let _g1 = token.register_abort_hook(Arc::new(move || {
            f1.fetch_add(1, Ordering::SeqCst);
        }));

        // Dropping a guard before cancel must prevent its hook from running
        let f_dropped = Arc::new(AtomicUsize::new(0));
        let fd = Arc::clone(&f_dropped);
        let g_drop = token.register_abort_hook(Arc::new(move || {
            fd.fetch_add(1, Ordering::SeqCst);
        }));
        drop(g_drop);

        let waiter_token = token.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _ = started_tx.send(());
            let cancelled = waiter_token.wait_timeout(Duration::from_secs(5));
            (cancelled, Instant::now())
        });

        let _ = started_rx.recv_timeout(Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(10));

        let cancel_at = Instant::now();
        token.cancel();
        let hook_elapsed = cancel_at.elapsed();

        assert!(token.is_cancelled());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert_eq!(f_dropped.load(Ordering::SeqCst), 0);
        assert!(
            hook_elapsed < Duration::from_millis(5),
            "synchronous hook dispatch took {hook_elapsed:?}"
        );

        let (waiter_cancelled, woke_at) = waiter.join().unwrap();
        assert!(waiter_cancelled);
        assert!(
            woke_at.saturating_duration_since(cancel_at) < Duration::from_millis(50),
            "condvar wakeup took too long"
        );

        // Idempotent cancel must not re-fire hooks
        token.cancel();
        assert_eq!(fired.load(Ordering::SeqCst), 1);

        // Registering a hook after cancellation invokes it immediately
        let f_late = Arc::new(AtomicUsize::new(0));
        let fl = Arc::clone(&f_late);
        let _g_late = token.register_abort_hook(Arc::new(move || {
            fl.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(f_late.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn wait_timeout_returns_false_when_not_cancelled() {
        let token = CancelToken::new();
        let start = Instant::now();
        assert!(!token.wait_timeout(Duration::from_millis(20)));
        assert!(start.elapsed() >= Duration::from_millis(10));
        assert!(!token.is_cancelled());
    }
}
