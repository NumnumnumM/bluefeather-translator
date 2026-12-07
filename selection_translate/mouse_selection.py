"""Recognize mouse gestures that can select text in a foreground Windows app."""

import ctypes
import logging
import os
import threading
import time
from ctypes import wintypes
from dataclasses import dataclass

from windows_selection import _bind, _Message


_WH_MOUSE_LL = 14
_WM_QUIT = 0x0012
_WM_MOUSEMOVE = 0x0200
_WM_LBUTTONDOWN = 0x0201
_WM_LBUTTONUP = 0x0202
_GA_ROOT = 2
_SM_CXDOUBLECLK = 36
_SM_CYDOUBLECLK = 37
_SM_CXDRAG = 68
_SM_CYDRAG = 69


class _MouseHookData(ctypes.Structure):
    _fields_ = [
        ("point", wintypes.POINT),
        ("mouse_data", wintypes.DWORD),
        ("flags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("extra_info", ctypes.c_size_t),
    ]


_HookProc = ctypes.WINFUNCTYPE(wintypes.LPARAM, ctypes.c_int, wintypes.WPARAM, wintypes.LPARAM)
_user32 = ctypes.WinDLL("user32", use_last_error=True)
_kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
_set_hook = _bind(
    _user32, "SetWindowsHookExW", wintypes.HANDLE,
    ctypes.c_int, _HookProc, wintypes.HMODULE, wintypes.DWORD,
)
_unhook = _bind(_user32, "UnhookWindowsHookEx", wintypes.BOOL, wintypes.HANDLE)
_next_hook = _bind(
    _user32, "CallNextHookEx", wintypes.LPARAM,
    wintypes.HANDLE, ctypes.c_int, wintypes.WPARAM, wintypes.LPARAM,
)
_peek_message = _bind(
    _user32, "PeekMessageW", wintypes.BOOL,
    ctypes.POINTER(_Message), wintypes.HWND, wintypes.UINT, wintypes.UINT, wintypes.UINT,
)
_get_message = _bind(
    _user32, "GetMessageW", wintypes.BOOL,
    ctypes.POINTER(_Message), wintypes.HWND, wintypes.UINT, wintypes.UINT,
)
_post_thread_message = _bind(
    _user32, "PostThreadMessageW", wintypes.BOOL,
    wintypes.DWORD, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM,
)
_window_from_point = _bind(_user32, "WindowFromPoint", wintypes.HWND, wintypes.POINT)
_get_foreground = _bind(_user32, "GetForegroundWindow", wintypes.HWND)
_get_ancestor = _bind(_user32, "GetAncestor", wintypes.HWND, wintypes.HWND, wintypes.UINT)
_get_window_process = _bind(
    _user32, "GetWindowThreadProcessId", wintypes.DWORD,
    wintypes.HWND, ctypes.POINTER(wintypes.DWORD),
)
_get_double_click_time = _bind(_user32, "GetDoubleClickTime", wintypes.UINT)
_get_system_metrics = _bind(_user32, "GetSystemMetrics", ctypes.c_int, ctypes.c_int)
_get_thread_id = _bind(_kernel32, "GetCurrentThreadId", wintypes.DWORD)
_get_module_handle = _bind(_kernel32, "GetModuleHandleW", wintypes.HMODULE, wintypes.LPCWSTR)


@dataclass
class _Press:
    window: int
    position: tuple[int, int]
    time: float
    multiple_click: bool
    dragged: bool = False


def _root_window(window):
    if not window:
        return None
    return _get_ancestor(window, _GA_ROOT) or window


class MouseSelection:
    """Report presses and selection gestures from a dedicated Windows hook thread.

    on_press(serial, position) fires on each left press. After an external
    drag or multiple click, on_gesture(serial, hwnd, position) can schedule a
    selection read. Both callbacks must return quickly.
    """

    def __init__(self, on_gesture, on_press):
        self._on_gesture = on_gesture
        self._on_press = on_press
        self._pid = os.getpid()
        self._serial = 0
        self._press = None
        self._previous_click = None
        self._thread = None
        self._thread_id = None
        self._ready = threading.Event()
        self._stopping = threading.Event()
        self._start_error = None

    def start(self):
        if self._thread is not None and self._thread.is_alive():
            return
        self._ready.clear()
        self._stopping.clear()
        self._start_error = None
        self._thread = threading.Thread(target=self._run, name="Windows selection mouse hook", daemon=True)
        self._thread.start()
        if not self._ready.wait(3):
            self.close()
            raise RuntimeError("划词鼠标监听启动超时。")
        if self._start_error:
            raise RuntimeError(self._start_error)

    def close(self):
        self._stopping.set()
        thread_id = self._thread_id
        if thread_id is not None:
            _post_thread_message(thread_id, _WM_QUIT, 0, 0)
        if self._thread is not None and self._thread is not threading.current_thread():
            self._thread.join(timeout=1)

    def _run(self):
        # Hook coordinates are physical screen pixels. Match them in WindowFromPoint.
        try:
            set_dpi_context = _bind(
                _user32, "SetThreadDpiAwarenessContext", wintypes.HANDLE, wintypes.HANDLE,
            )
            set_dpi_context(wintypes.HANDLE(-4))  # DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
        except AttributeError:
            pass

        self._drag_x = max(1, abs(_get_system_metrics(_SM_CXDRAG)))
        self._drag_y = max(1, abs(_get_system_metrics(_SM_CYDRAG)))
        self._double_x = max(1, _get_system_metrics(_SM_CXDOUBLECLK) // 2)
        self._double_y = max(1, _get_system_metrics(_SM_CYDOUBLECLK) // 2)
        self._double_seconds = _get_double_click_time() / 1000
        self._press = self._previous_click = None
        message = _Message()
        _peek_message(ctypes.byref(message), None, 0, 0, 0)  # Create the thread message queue.
        self._thread_id = _get_thread_id()
        callback = _HookProc(self._handle_mouse)
        hook = _set_hook(_WH_MOUSE_LL, callback, _get_module_handle(None), 0)
        if not hook:
            self._start_error = f"划词鼠标监听启动失败（Windows 错误 {ctypes.get_last_error()}）。"
        self._ready.set()
        try:
            while hook and not self._stopping.is_set():
                if _get_message(ctypes.byref(message), None, 0, 0) <= 0:
                    break
        finally:
            if hook:
                _unhook(hook)
            self._thread_id = None

    def _handle_mouse(self, code, message, data):
        try:
            is_button = message in (_WM_LBUTTONDOWN, _WM_LBUTTONUP)
            is_drag_move = message == _WM_MOUSEMOVE and self._press is not None
            if code == 0 and (is_button or is_drag_move) and not self._stopping.is_set():
                point = _MouseHookData.from_address(data).point
                position = (point.x, point.y)
                if message == _WM_LBUTTONDOWN:
                    self._button_down(point, position)
                elif message == _WM_LBUTTONUP:
                    self._button_up(position)
                else:
                    self._record_drag(position)
        except Exception:
            logging.getLogger(__name__).exception("Windows mouse selection callback failed")
        return _next_hook(None, code, message, data)

    def _button_down(self, point, position):
        self._serial += 1
        self._on_press(self._serial, position)
        self._press = None
        window = _root_window(_window_from_point(point))
        process = wintypes.DWORD()
        if not window or not _get_window_process(window, ctypes.byref(process)) or process.value == self._pid:
            self._previous_click = None
            return

        previous = self._previous_click
        now = time.monotonic()
        multiple_click = (
            previous is not None
            and previous.window == window
            and now - previous.time <= self._double_seconds
            and abs(previous.position[0] - position[0]) <= self._double_x
            and abs(previous.position[1] - position[1]) <= self._double_y
        )
        self._press = _Press(window, position, now, multiple_click)

    def _record_drag(self, position):
        press = self._press
        if not press.dragged:
            press.dragged = (
                abs(press.position[0] - position[0]) >= self._drag_x
                or abs(press.position[1] - position[1]) >= self._drag_y
            )

    def _button_up(self, position):
        press = self._press
        if press is None:
            return
        self._record_drag(position)
        self._press = None
        foreground = _root_window(_get_foreground())
        if foreground != press.window:
            self._previous_click = None
            return
        self._previous_click = None if press.dragged else press
        if press.dragged or press.multiple_click:
            self._on_gesture(self._serial, foreground, position)
