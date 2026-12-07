"""Own the Windows notification-area icon and its native context menu."""

import ctypes
import logging
import threading
import time
from ctypes import wintypes

from release_info import PRODUCT_NAME
from windows_selection import _bind, _Message


_WM_NULL = 0
_WM_CONTEXTMENU = 0x007B
_WM_TIMER = 0x0113
_WM_LBUTTONUP = 0x0202
_WM_RBUTTONUP = 0x0205
_NIN_SELECT = 0x0400
_NIN_KEYSELECT = 0x0401
_WM_TRAY = 0x8041
_WM_SHUTDOWN = 0x8042
_ICON_ID = 1
_RETRY_TIMER = 1

_NIM_ADD = 0
_NIM_MODIFY = 1
_NIM_DELETE = 2
_NIM_SETFOCUS = 3
_NIM_SETVERSION = 4
_NOTIFYICON_VERSION_4 = 4
_ICON_FLAGS = 0x0087  # NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP

_MENU_OPEN = 1
_MENU_STARTUP = 2
_MENU_EXIT = 3
_MENU_SCREENSHOT = 4
_MF_CHECKED = 0x0008
_MF_SEPARATOR = 0x0800
_MENU_FLAGS = 0x01A2  # TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON

_WindowProc = ctypes.WINFUNCTYPE(
    wintypes.LPARAM, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM,
)


class _WindowClass(ctypes.Structure):
    _fields_ = [
        ("size", wintypes.UINT),
        ("style", wintypes.UINT),
        ("procedure", _WindowProc),
        ("class_extra", ctypes.c_int),
        ("window_extra", ctypes.c_int),
        ("instance", wintypes.HINSTANCE),
        ("icon", wintypes.HICON),
        ("cursor", wintypes.HANDLE),
        ("background", wintypes.HBRUSH),
        ("menu_name", wintypes.LPCWSTR),
        ("class_name", wintypes.LPCWSTR),
        ("small_icon", wintypes.HICON),
    ]


class _Guid(ctypes.Structure):
    _fields_ = [
        ("data1", wintypes.DWORD),
        ("data2", wintypes.WORD),
        ("data3", wintypes.WORD),
        ("data4", ctypes.c_ubyte * 8),
    ]


class _IconData(ctypes.Structure):
    _fields_ = [
        ("size", wintypes.DWORD),
        ("window", wintypes.HWND),
        ("id", wintypes.UINT),
        ("flags", wintypes.UINT),
        ("message", wintypes.UINT),
        ("icon", wintypes.HICON),
        ("tip", wintypes.WCHAR * 128),
        ("state", wintypes.DWORD),
        ("state_mask", wintypes.DWORD),
        ("info", wintypes.WCHAR * 256),
        ("version", wintypes.UINT),
        ("info_title", wintypes.WCHAR * 64),
        ("info_flags", wintypes.DWORD),
        ("guid", _Guid),
        ("balloon_icon", wintypes.HICON),
    ]


class _IconIdentifier(ctypes.Structure):
    _fields_ = [
        ("size", wintypes.DWORD),
        ("window", wintypes.HWND),
        ("id", wintypes.UINT),
        ("guid", _Guid),
    ]


_user32 = ctypes.WinDLL("user32", use_last_error=True)
_kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
_shell32 = ctypes.WinDLL("shell32", use_last_error=True)

_get_module_handle = _bind(_kernel32, "GetModuleHandleW", wintypes.HMODULE, wintypes.LPCWSTR)
_register_class = _bind(_user32, "RegisterClassExW", wintypes.ATOM, ctypes.POINTER(_WindowClass))
_unregister_class = _bind(_user32, "UnregisterClassW", wintypes.BOOL, wintypes.LPCWSTR, wintypes.HINSTANCE)
_register_message = _bind(_user32, "RegisterWindowMessageW", wintypes.UINT, wintypes.LPCWSTR)
_create_window = _bind(
    _user32, "CreateWindowExW", wintypes.HWND,
    wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD,
    ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
    wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID,
)
_destroy_window = _bind(_user32, "DestroyWindow", wintypes.BOOL, wintypes.HWND)
_default_window_proc = _bind(
    _user32, "DefWindowProcW", wintypes.LPARAM,
    wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM,
)
_get_message = _bind(
    _user32, "GetMessageW", wintypes.BOOL,
    ctypes.POINTER(_Message), wintypes.HWND, wintypes.UINT, wintypes.UINT,
)
_dispatch_message = _bind(_user32, "DispatchMessageW", wintypes.LPARAM, ctypes.POINTER(_Message))
_post_message = _bind(
    _user32, "PostMessageW", wintypes.BOOL,
    wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM,
)
_post_quit = _bind(_user32, "PostQuitMessage", None, ctypes.c_int)
_set_timer = _bind(
    _user32, "SetTimer", ctypes.c_size_t,
    wintypes.HWND, ctypes.c_size_t, wintypes.UINT, wintypes.LPVOID,
)
_kill_timer = _bind(_user32, "KillTimer", wintypes.BOOL, wintypes.HWND, ctypes.c_size_t)

_get_metric = _bind(_user32, "GetSystemMetrics", ctypes.c_int, ctypes.c_int)
_load_image = _bind(
    _user32, "LoadImageW", wintypes.HANDLE,
    wintypes.HINSTANCE, wintypes.LPCWSTR, wintypes.UINT, ctypes.c_int, ctypes.c_int, wintypes.UINT,
)
_load_icon = _bind(_user32, "LoadIconW", wintypes.HICON, wintypes.HINSTANCE, wintypes.LPCWSTR)
_destroy_icon = _bind(_user32, "DestroyIcon", wintypes.BOOL, wintypes.HICON)
_notify_icon = _bind(_shell32, "Shell_NotifyIconW", wintypes.BOOL, wintypes.DWORD, ctypes.POINTER(_IconData))
_get_icon_rect = _bind(
    _shell32, "Shell_NotifyIconGetRect", wintypes.LONG,
    ctypes.POINTER(_IconIdentifier), ctypes.POINTER(wintypes.RECT),
)

_get_cursor = _bind(_user32, "GetCursorPos", wintypes.BOOL, ctypes.POINTER(wintypes.POINT))
_set_foreground = _bind(_user32, "SetForegroundWindow", wintypes.BOOL, wintypes.HWND)
_create_menu = _bind(_user32, "CreatePopupMenu", wintypes.HMENU)
_append_menu = _bind(
    _user32, "AppendMenuW", wintypes.BOOL,
    wintypes.HMENU, wintypes.UINT, ctypes.c_size_t, wintypes.LPCWSTR,
)
_set_default_menu_item = _bind(
    _user32, "SetMenuDefaultItem", wintypes.BOOL, wintypes.HMENU, wintypes.UINT, wintypes.UINT,
)
_track_menu = _bind(
    _user32, "TrackPopupMenuEx", ctypes.c_int,
    wintypes.HMENU, wintypes.UINT, ctypes.c_int, ctypes.c_int, wintypes.HWND, wintypes.LPVOID,
)
_end_menu = _bind(_user32, "EndMenu", wintypes.BOOL)
_destroy_menu = _bind(_user32, "DestroyMenu", wintypes.BOOL, wintypes.HMENU)
_logger = logging.getLogger(__name__)


class TrayIcon:
    """Run a notification-area icon on a dedicated Win32 message thread.

    Callbacks execute on that thread. Queue requests to the GUI thread.
    """

    def __init__(
        self, icon_path, on_open, on_exit, *, on_screenshot=None, on_toggle_startup=None, startup_enabled=False,
    ):
        self._icon_path = str(icon_path) if icon_path else None
        self._on_open = on_open
        self._on_exit = on_exit
        self._on_screenshot = on_screenshot
        self._on_toggle_startup = on_toggle_startup
        self._startup_enabled = bool(startup_enabled)
        self._thread = None
        self._ready = threading.Event()
        self._closing = threading.Event()
        self._start_error = None
        self._window = None
        self._taskbar_created = None
        self._icon_data = None
        self._modern_events = False
        self._tracking_menu = False
        self._last_open = float("-inf")

    def start(self):
        if self._thread is not None and self._thread.is_alive():
            return
        self._ready.clear()
        self._closing.clear()
        self._start_error = None
        self._last_open = float("-inf")
        self._thread = threading.Thread(target=self._run, name="Windows notification area", daemon=True)
        self._thread.start()
        if not self._ready.wait(3):
            self.close()
            raise RuntimeError("任务栏通知区域初始化超时。")
        if self._start_error:
            self.close()
            raise RuntimeError(self._start_error)

    def close(self):
        self._closing.set()
        if self._window:
            _post_message(self._window, _WM_SHUTDOWN, 0, 0)
        if self._thread is not None and self._thread is not threading.current_thread():
            self._thread.join(timeout=1)

    def set_startup_enabled(self, enabled):
        self._startup_enabled = bool(enabled)

    def _run(self):
        instance = _get_module_handle(None)
        procedure = _WindowProc(self._window_proc)
        class_name = f"HyMTTranslateTray.{id(self):x}"
        window_class = _WindowClass(
            size=ctypes.sizeof(_WindowClass),
            procedure=procedure,
            instance=instance,
            class_name=class_name,
        )
        registered = False
        owned_icon = None
        try:
            registered = bool(_register_class(ctypes.byref(window_class)))
            if not registered:
                raise RuntimeError("无法创建任务栏通知区域窗口。")
            self._taskbar_created = _register_message("TaskbarCreated")
            # A hidden top-level window receives Explorer broadcasts, including TaskbarCreated.
            self._window = _create_window(
                0x0080, class_name, PRODUCT_NAME, 0x80000000,  # WS_EX_TOOLWINDOW, WS_POPUP
                0, 0, 0, 0, None, None, instance, None,
            )
            if not self._window:
                raise RuntimeError("无法创建任务栏通知区域窗口。")
            if self._icon_path:
                owned_icon = _load_image(
                    None, self._icon_path, 1, _get_metric(49), _get_metric(50), 0x0010,
                )  # IMAGE_ICON, SM_CXSMICON, SM_CYSMICON, LR_LOADFROMFILE
            default_icon = ctypes.cast(ctypes.c_void_p(32512), wintypes.LPCWSTR)  # IDI_APPLICATION
            icon = owned_icon or _load_icon(None, default_icon)
            if not icon:
                raise RuntimeError("无法加载任务栏图标。")
            self._icon_data = _IconData(
                size=ctypes.sizeof(_IconData),
                window=self._window,
                id=_ICON_ID,
                flags=_ICON_FLAGS,
                message=_WM_TRAY,
                icon=icon,
                tip=PRODUCT_NAME,
                version=_NOTIFYICON_VERSION_4,
            )
            # At sign-in, Explorer may still be creating the notification area.
            for _ in range(8):
                if self._closing.is_set():
                    return
                if self._add_icon():
                    break
                self._closing.wait(0.15)
            else:
                raise RuntimeError("无法将图标添加到任务栏通知区域。")

            self._ready.set()
            message = _Message()
            while not self._closing.is_set() and _get_message(ctypes.byref(message), None, 0, 0) > 0:
                _dispatch_message(ctypes.byref(message))
        except Exception as error:
            if not self._ready.is_set():
                self._start_error = str(error)
            else:
                _logger.exception("Notification-area message loop failed")
        finally:
            if self._window:
                _kill_timer(self._window, _RETRY_TIMER)
                if self._icon_data is not None:
                    _notify_icon(_NIM_DELETE, ctypes.byref(self._icon_data))
                _destroy_window(self._window)
            self._window = None
            self._icon_data = None
            if owned_icon:
                _destroy_icon(owned_icon)
            if registered:
                _unregister_class(class_name, instance)
            self._ready.set()

    def _add_icon(self, *, restoring=False):
        data = ctypes.byref(self._icon_data)
        if not _notify_icon(_NIM_ADD, data):
            if not restoring or not _notify_icon(_NIM_MODIFY, data):
                return False
        self._modern_events = bool(_notify_icon(_NIM_SETVERSION, data))
        return True

    def _window_proc(self, window, message, wparam, lparam):
        try:
            if message == _WM_SHUTDOWN:
                if self._tracking_menu:
                    _end_menu()
                _post_quit(0)
                return 0
            if message == _WM_TRAY:
                if not self._closing.is_set():
                    self._tray_event(window, wparam, lparam)
                return 0
            if self._icon_data is not None and (
                message == self._taskbar_created or message == _WM_TIMER and wparam == _RETRY_TIMER
            ):
                if self._add_icon(restoring=True):
                    _kill_timer(window, _RETRY_TIMER)
                elif message == self._taskbar_created:
                    _set_timer(window, _RETRY_TIMER, 1000, None)
                return 0
        except Exception:
            _logger.exception("Notification-area callback failed")
        return _default_window_proc(window, message, wparam, lparam)

    def _tray_event(self, window, wparam, lparam):
        if self._modern_events:
            event = lparam & 0xFFFF
            icon_id = (lparam >> 16) & 0xFFFF
            menu_event = _WM_CONTEXTMENU
        else:
            event, icon_id, menu_event = lparam, wparam, _WM_RBUTTONUP
        if icon_id != _ICON_ID or self._tracking_menu:
            return
        if event == menu_event:
            self._show_menu(window)
        elif event in (_WM_LBUTTONUP, _NIN_SELECT, _NIN_KEYSELECT):
            now = time.monotonic()
            # Explorer can report a mouse-up and NIN_SELECT for the same click.
            if now - self._last_open >= 0.15:
                self._last_open = now
                self._on_open()

    def _show_menu(self, window):
        menu = _create_menu()
        if not menu:
            return
        self._tracking_menu = True
        try:
            _append_menu(menu, 0, _MENU_OPEN, f"打开{PRODUCT_NAME}")
            _set_default_menu_item(menu, _MENU_OPEN, 0)
            if self._on_screenshot is not None:
                _append_menu(menu, 0, _MENU_SCREENSHOT, "截屏翻译")
            if self._on_toggle_startup is not None:
                flags = _MF_CHECKED if self._startup_enabled else 0
                _append_menu(menu, flags, _MENU_STARTUP, "开机自动启动")
            _append_menu(menu, _MF_SEPARATOR, 0, None)
            _append_menu(menu, 0, _MENU_EXIT, "退出")
            point = self._menu_point(window)
            # These calls let the native menu dismiss when the user clicks elsewhere.
            _set_foreground(window)
            command = _track_menu(menu, _MENU_FLAGS, point.x, point.y, window, None)
            _post_message(window, _WM_NULL, 0, 0)
        finally:
            _destroy_menu(menu)
            self._tracking_menu = False
        if self._closing.is_set():
            return
        if command == _MENU_OPEN:
            self._on_open()
        elif command == _MENU_SCREENSHOT and self._on_screenshot is not None:
            self._on_screenshot()
        elif command == _MENU_STARTUP and self._on_toggle_startup is not None:
            self._on_toggle_startup()
        elif command == _MENU_EXIT:
            self._on_exit()
        else:
            _notify_icon(_NIM_SETFOCUS, ctypes.byref(self._icon_data))

    @staticmethod
    def _menu_point(window):
        point = wintypes.POINT()
        has_cursor = _get_cursor(ctypes.byref(point))
        identifier = _IconIdentifier(size=ctypes.sizeof(_IconIdentifier), window=window, id=_ICON_ID)
        rect = wintypes.RECT()
        if _get_icon_rect(ctypes.byref(identifier), ctypes.byref(rect)) == 0:
            if not has_cursor or not (rect.left <= point.x < rect.right and rect.top <= point.y < rect.bottom):
                return wintypes.POINT(rect.left, rect.top)
        return point
