"""Read the foreground selection after the user presses Ctrl+Alt+T."""

import ctypes
from ctypes import wintypes
import queue
import threading
import time
from collections.abc import Callable
from concurrent.futures import Future, TimeoutError

from interaction_settings import InteractionSettings
from rich_clipboard import HTML_FORMAT, MAX_HTML_BYTES, decode_cf_html, encode_cf_html
from rich_text import RichText
from translation_backend import MAX_DOCUMENT_CHARS


_SELECTION_HOTKEY = 1
_SCREENSHOT_HOTKEY = 2
_WM_HOTKEY = 0x0312
_PM_REMOVE = 1
_PM_QS_SENDMESSAGE = 0x00400000
_HWND_MESSAGE = wintypes.HWND(-3)

_VK_CONTROL = 0x11
_MODIFIER_KEYS = (0x10, _VK_CONTROL, 0x12, 0x5B, 0x5C)
_KEYEVENTF_KEYUP = 2
_INPUT_KEYBOARD = 1

_CF_BITMAP = 2
_CF_METAFILEPICT = 3
_CF_PALETTE = 9
_CF_UNICODETEXT = 13
_CF_ENHMETAFILE = 14
_CF_OWNERDISPLAY = 0x0080
_DISPLAY_FORMAT_TYPES = {0x0082: _CF_BITMAP, 0x0083: _CF_METAFILEPICT, 0x008E: _CF_ENHMETAFILE}
_GMEM_MOVEABLE = 2
_POLL_INTERVAL = 0.02
_COPY_TIMEOUT = 1.0


class _Message(ctypes.Structure):
    _fields_ = [
        ("hwnd", wintypes.HWND),
        ("message", wintypes.UINT),
        ("wParam", wintypes.WPARAM),
        ("lParam", wintypes.LPARAM),
        ("time", wintypes.DWORD),
        ("pt", wintypes.POINT),
        ("lPrivate", wintypes.DWORD),
    ]


class _KeyboardInput(ctypes.Structure):
    _fields_ = [
        ("wVk", wintypes.WORD),
        ("wScan", wintypes.WORD),
        ("dwFlags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("dwExtraInfo", ctypes.c_size_t),
    ]


class _MouseInput(ctypes.Structure):
    _fields_ = [
        ("dx", wintypes.LONG),
        ("dy", wintypes.LONG),
        ("mouseData", wintypes.DWORD),
        ("dwFlags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("dwExtraInfo", ctypes.c_size_t),
    ]


class _InputPayload(ctypes.Union):
    # The mouse member gives the union the size and alignment required by SendInput.
    _fields_ = [("keyboard", _KeyboardInput), ("mouse", _MouseInput)]


class _Input(ctypes.Structure):
    _fields_ = [("type", wintypes.DWORD), ("payload", _InputPayload)]


class _MetafilePicture(ctypes.Structure):
    _fields_ = [
        ("mm", wintypes.LONG),
        ("xExt", wintypes.LONG),
        ("yExt", wintypes.LONG),
        ("hMF", wintypes.HANDLE),
    ]


def _bind(library, name, result_type, *argument_types):
    function = getattr(library, name)
    function.restype = result_type
    function.argtypes = argument_types
    return function


_user = ctypes.WinDLL("user32", use_last_error=True)
_kernel = ctypes.WinDLL("kernel32", use_last_error=True)
_ole = ctypes.WinDLL("ole32", use_last_error=True)
_gdi = ctypes.WinDLL("gdi32", use_last_error=True)

_create_window = _bind(
    _user, "CreateWindowExW", wintypes.HWND,
    wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD,
    ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
    wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID,
)
_destroy_window = _bind(_user, "DestroyWindow", wintypes.BOOL, wintypes.HWND)
_register_hotkey = _bind(
    _user, "RegisterHotKey", wintypes.BOOL, wintypes.HWND, ctypes.c_int, wintypes.UINT, wintypes.UINT,
)
_unregister_hotkey = _bind(_user, "UnregisterHotKey", wintypes.BOOL, wintypes.HWND, ctypes.c_int)
_peek_message = _bind(
    _user, "PeekMessageW", wintypes.BOOL, ctypes.POINTER(_Message),
    wintypes.HWND, wintypes.UINT, wintypes.UINT, wintypes.UINT,
)
_dispatch_message = _bind(_user, "DispatchMessageW", wintypes.LPARAM, ctypes.POINTER(_Message))
_get_foreground = _bind(_user, "GetForegroundWindow", wintypes.HWND)
_get_window_process = _bind(
    _user, "GetWindowThreadProcessId", wintypes.DWORD, wintypes.HWND, ctypes.POINTER(wintypes.DWORD),
)
_get_cursor = _bind(_user, "GetCursorPos", wintypes.BOOL, ctypes.POINTER(wintypes.POINT))
_get_key_state = _bind(_user, "GetAsyncKeyState", wintypes.SHORT, ctypes.c_int)
_send_input = _bind(
    _user, "SendInput", wintypes.UINT, wintypes.UINT, ctypes.POINTER(_Input), ctypes.c_int,
)

_open_clipboard = _bind(_user, "OpenClipboard", wintypes.BOOL, wintypes.HWND)
_close_clipboard = _bind(_user, "CloseClipboard", wintypes.BOOL)
_empty_clipboard = _bind(_user, "EmptyClipboard", wintypes.BOOL)
_clipboard_sequence = _bind(_user, "GetClipboardSequenceNumber", wintypes.DWORD)
_clipboard_owner = _bind(_user, "GetClipboardOwner", wintypes.HWND)
_enum_formats = _bind(_user, "EnumClipboardFormats", wintypes.UINT, wintypes.UINT)
_format_name = _bind(
    _user, "GetClipboardFormatNameW", ctypes.c_int, wintypes.UINT, wintypes.LPWSTR, ctypes.c_int,
)
_format_available = _bind(_user, "IsClipboardFormatAvailable", wintypes.BOOL, wintypes.UINT)
_get_clipboard = _bind(_user, "GetClipboardData", wintypes.HANDLE, wintypes.UINT)
_set_clipboard = _bind(_user, "SetClipboardData", wintypes.HANDLE, wintypes.UINT, wintypes.HANDLE)
_register_clipboard_format = _bind(_user, "RegisterClipboardFormatW", wintypes.UINT, wintypes.LPCWSTR)
_CF_HTML = _register_clipboard_format(HTML_FORMAT)
_duplicate_data = _bind(
    _ole, "OleDuplicateData", wintypes.HANDLE, wintypes.HANDLE, wintypes.WORD, wintypes.UINT,
)
_global_size = _bind(_kernel, "GlobalSize", ctypes.c_size_t, wintypes.HANDLE)
_global_alloc = _bind(_kernel, "GlobalAlloc", wintypes.HANDLE, wintypes.UINT, ctypes.c_size_t)
_global_lock = _bind(_kernel, "GlobalLock", wintypes.LPVOID, wintypes.HANDLE)
_global_unlock = _bind(_kernel, "GlobalUnlock", wintypes.BOOL, wintypes.HANDLE)
_global_free = _bind(_kernel, "GlobalFree", wintypes.HANDLE, wintypes.HANDLE)
_delete_object = _bind(_gdi, "DeleteObject", wintypes.BOOL, wintypes.HANDLE)
_delete_metafile = _bind(_gdi, "DeleteMetaFile", wintypes.BOOL, wintypes.HANDLE)
_copy_enh_metafile = _bind(_gdi, "CopyEnhMetaFileW", wintypes.HANDLE, wintypes.HANDLE, wintypes.LPCWSTR)
_delete_enh_metafile = _bind(_gdi, "DeleteEnhMetaFile", wintypes.BOOL, wintypes.HANDLE)


def _window_process(window):
    process = wintypes.DWORD()
    if window:
        _get_window_process(window, ctypes.byref(process))
    return process.value


def _key_event(key, flags=0):
    return _Input(_INPUT_KEYBOARD, _InputPayload(keyboard=_KeyboardInput(key, 0, flags, 0, 0)))


def _send_copy():
    events = (_Input * 4)(
        _key_event(_VK_CONTROL), _key_event(ord("C")),
        _key_event(ord("C"), _KEYEVENTF_KEYUP), _key_event(_VK_CONTROL, _KEYEVENTF_KEYUP),
    )
    sent = _send_input(len(events), events, ctypes.sizeof(_Input))
    if sent == len(events):
        return
    # Release keys pressed by a partially delivered chord.
    if sent:
        release = (_Input * 2)(events[2], events[3])
        _send_input(len(release), release, ctypes.sizeof(_Input))
    raise RuntimeError("无法向当前窗口发送复制快捷键。可以手动复制，再粘贴到翻译窗口。")


def _clipboard_formats():
    fmt = 0
    while True:
        ctypes.set_last_error(0)
        fmt = _enum_formats(fmt)
        if not fmt:
            if ctypes.get_last_error():
                raise RuntimeError("无法读取原剪贴板内容，请再试一次。")
            return
        yield fmt


def _free_duplicate(fmt, handle):
    kind = _DISPLAY_FORMAT_TYPES.get(fmt, fmt)
    if kind in (_CF_BITMAP, _CF_PALETTE):
        _delete_object(handle)
    elif kind == _CF_ENHMETAFILE:
        _delete_enh_metafile(handle)
    else:
        if kind == _CF_METAFILEPICT:
            address = _global_lock(handle)
            if address:
                _delete_metafile(_MetafilePicture.from_address(address).hMF)
                _global_unlock(handle)
        _global_free(handle)


def _backup_clipboard(duplicates):
    for fmt in _clipboard_formats():
        # Owner-display and private handles can depend on the original owner's window.
        if fmt == _CF_OWNERDISPLAY or 0x0200 <= fmt <= 0x03FF:
            raise RuntimeError("原剪贴板包含无法保留的应用专用格式。可以手动复制并粘贴待译文字。")
        ctypes.set_last_error(0)
        data = _get_clipboard(fmt)
        if not data:
            if ctypes.get_last_error() == 0 and fmt >= 0xC000:
                name = ctypes.create_unicode_buffer(256)
                _format_name(fmt, name, len(name))
                # Windows can advertise this metadata with no backing data.
                if name.value == "EnterpriseDataProtectionId":
                    continue
            raise RuntimeError("暂时无法备份原剪贴板。可以重试，或手动复制并粘贴待译文字。")
        kind = _DISPLAY_FORMAT_TYPES.get(fmt, fmt)
        if kind == _CF_ENHMETAFILE:
            duplicate = _copy_enh_metafile(data, None)
        else:
            duplicate = _duplicate_data(data, kind, _GMEM_MOVEABLE)
        if not duplicate:
            raise RuntimeError("暂时无法备份原剪贴板。可以重试，或手动复制并粘贴待译文字。")
        duplicates[fmt] = duplicate


def _restore_clipboard(duplicates):
    if not _empty_clipboard():
        raise RuntimeError("未能恢复原剪贴板内容。")
    failed = False
    for fmt, handle in list(duplicates.items()):
        if _set_clipboard(fmt, handle):
            del duplicates[fmt]  # Windows now owns this handle.
        else:
            failed = True
    if failed:
        raise RuntimeError("未能完整恢复原剪贴板内容。")


def _selection_text():
    handle = _get_clipboard(_CF_UNICODETEXT)
    if not handle:
        raise RuntimeError("当前应用没有复制出文字。请确认文字已选中并支持 Ctrl+C。")
    size = _global_size(handle)
    address = _global_lock(handle)
    if not address:
        raise RuntimeError("无法读取复制的文字，请再试一次。")
    try:
        bytes_to_read = min(size - size % 2, (MAX_DOCUMENT_CHARS + 1) * 4)
        data = ctypes.string_at(address, bytes_to_read)
        value = data.decode("utf-16-le", errors="replace").split("\0", 1)[0][:MAX_DOCUMENT_CHARS + 1]
        if not value.strip():
            raise RuntimeError("选中的文字为空。")
        return value
    finally:
        _global_unlock(handle)


def _selection_html():
    if not _CF_HTML or not _format_available(_CF_HTML):
        return None
    handle = _get_clipboard(_CF_HTML)
    if not handle:
        return None
    size = _global_size(handle)
    if not 0 < size <= MAX_HTML_BYTES:
        return None
    address = _global_lock(handle)
    if not address:
        return None
    try:
        return ctypes.string_at(address, size)
    finally:
        _global_unlock(handle)


def _allocate_clipboard_data(data):
    handle = _global_alloc(_GMEM_MOVEABLE, len(data))
    if not handle:
        raise OSError("无法分配剪贴板内存。")
    address = _global_lock(handle)
    if not address:
        _global_free(handle)
        raise OSError("无法写入剪贴板。")
    try:
        ctypes.memmove(address, data, len(data))
    finally:
        _global_unlock(handle)
    return handle


def copy_formatted_text(window, content):
    """Publish Unicode text and HTML together for rich and plain paste targets."""
    unicode = content.text.replace("\r\n", "\n").replace("\r", "\n").replace("\n", "\r\n")
    handles = {_CF_UNICODETEXT: _allocate_clipboard_data(unicode.encode("utf-16-le", errors="replace") + b"\0\0")}
    try:
        if _CF_HTML:
            handles[_CF_HTML] = _allocate_clipboard_data(encode_cf_html(content))
        deadline = time.monotonic() + 0.12
        while not _open_clipboard(window):
            if time.monotonic() >= deadline:
                raise OSError("剪贴板正被其他程序使用，请再试一次。")
            time.sleep(_POLL_INTERVAL)
        try:
            if not _empty_clipboard():
                raise OSError("无法写入剪贴板。")
            for format_id, handle in list(handles.items()):
                if _set_clipboard(format_id, handle):
                    del handles[format_id]  # Windows now owns this allocation.
                elif format_id == _CF_UNICODETEXT:
                    raise OSError("无法写入剪贴板。")
        finally:
            _close_clipboard()
    finally:
        for handle in handles.values():
            _global_free(handle)


class WindowsSelection:
    """Call on_text or on_error on the hotkey thread; post to the GUI's queue there."""

    def __init__(self, on_text: Callable[[RichText], None], on_error: Callable[[str], None],
                 *, settings=None, on_screenshot=None):
        self._on_text = on_text
        self._on_error = on_error
        self._on_screenshot = on_screenshot
        self._settings = settings or InteractionSettings()
        self._changes = queue.SimpleQueue()
        self._ready = threading.Event()
        self._stopping = threading.Event()
        self._thread = None
        self._start_error = None
        self._position = None

    def start(self):
        if self._thread is not None and self._thread.is_alive():
            return
        self._ready.clear()
        self._stopping.clear()
        self._start_error = None
        self._thread = threading.Thread(target=self._run, name="Windows selection hotkey", daemon=True)
        self._thread.start()
        if not self._ready.wait(3):
            self.close()
            raise RuntimeError("全局快捷键启动超时。")
        if self._start_error:
            raise RuntimeError(self._start_error)

    def close(self):
        self._stopping.set()
        if self._thread is not None and self._thread is not threading.current_thread():
            self._thread.join(timeout=_COPY_TIMEOUT + 0.25)

    def get_cursor_position(self) -> tuple[int, int] | None:
        """Return the pointer position from the most recent hotkey press."""
        return self._position

    def configure(self, settings):
        """Register both shortcuts on the owning thread before accepting the change."""
        if self._thread is None or not self._thread.is_alive():
            raise RuntimeError("快捷键服务未启动。请重新打开应用。")
        future = Future()
        self._changes.put((settings, future))
        try:
            future.result(timeout=3.5)
        except TimeoutError:
            if future.cancel():
                raise RuntimeError("快捷键服务正忙，请再试一次。") from None
            future.result()

    def _bindings(self, settings):
        keys = {_SELECTION_HOTKEY: settings.selection}
        if self._on_screenshot:
            keys[_SCREENSHOT_HOTKEY] = settings.screenshot
        return keys

    @staticmethod
    def _register(window, action, key):
        if _register_hotkey(window, action, key.flags, key.vk):
            return
        error = ctypes.get_last_error()
        if error == 1409:  # ERROR_HOTKEY_ALREADY_REGISTERED
            raise RuntimeError(f"{key.label} 已被其他程序占用。")
        raise RuntimeError(f"无法注册 {key.label}（Windows 错误 {error}）。")

    def _apply_bindings(self, window, active, settings):
        desired = self._bindings(settings)
        removed = {action: key for action, key in active.items() if desired.get(action) != key}
        for action in removed:
            _unregister_hotkey(window, action)
            del active[action]
        added = []
        try:
            for action, key in desired.items():
                if action not in active:
                    self._register(window, action, key)
                    active[action] = key
                    added.append(action)
        except RuntimeError as error:
            for action in added:
                _unregister_hotkey(window, action)
                del active[action]
            recovery_errors = []
            for action, key in removed.items():
                try:
                    self._register(window, action, key)
                    active[action] = key
                except RuntimeError as recovery_error:
                    recovery_errors.append(str(recovery_error))
            if recovery_errors:
                raise RuntimeError(" ".join((str(error), *recovery_errors))) from error
            raise
        self._settings = settings

    def _run(self):
        window = _create_window(0, "STATIC", None, 0, 0, 0, 0, 0, _HWND_MESSAGE, None, None, None)
        if not window:
            self._start_error = "无法创建全局快捷键窗口。"
            self._ready.set()
            return

        active = {}
        errors = []
        for action, key in self._bindings(self._settings).items():
            try:
                self._register(window, action, key)
                active[action] = key
            except RuntimeError as error:
                errors.append(str(error))
        self._start_error = " ".join(errors) if errors else None
        self._ready.set()
        try:
            self._message_loop(window, active)
        finally:
            for action in active:
                _unregister_hotkey(window, action)
            _destroy_window(window)

    def _message_loop(self, window, active):
        message = _Message()
        while not self._stopping.is_set():
            try:
                settings, future = self._changes.get_nowait()
            except queue.Empty:
                pass
            else:
                if future.set_running_or_notify_cancel():
                    try:
                        self._apply_bindings(window, active, settings)
                    except RuntimeError as error:
                        future.set_exception(error)
                    else:
                        future.set_result(None)
            if not _peek_message(ctypes.byref(message), None, 0, 0, _PM_REMOVE):
                self._stopping.wait(_POLL_INTERVAL)
                continue
            if message.message == _WM_HOTKEY and message.wParam == _SCREENSHOT_HOTKEY and self._on_screenshot:
                self._on_screenshot()
            elif message.message == _WM_HOTKEY and message.wParam == _SELECTION_HOTKEY:
                point = wintypes.POINT()
                self._position = (point.x, point.y) if _get_cursor(ctypes.byref(point)) else None
                try:
                    selection = self._capture(window)
                except RuntimeError as error:
                    if not self._stopping.is_set():
                        self._on_error(str(error))
                else:
                    if selection is not None and not self._stopping.is_set():
                        self._on_text(selection)
            else:
                _dispatch_message(ctypes.byref(message))

    def _capture(self, window):
        foreground = _get_foreground()
        source_process = _window_process(foreground)
        if not source_process:
            raise RuntimeError("找不到当前应用窗口，请选中文字后重试。")

        release_deadline = time.monotonic() + 1.5
        while any(_get_key_state(key) & 0x8000 for key in _MODIFIER_KEYS):
            if self._stopping.wait(_POLL_INTERVAL):
                return None
            if time.monotonic() >= release_deadline:
                raise RuntimeError("请松开快捷键，再按一次完成划词翻译。")

        duplicates = {}
        try:
            deadline = time.monotonic() + 0.25
            while not _open_clipboard(window):
                if self._stopping.wait(_POLL_INTERVAL):
                    return None
                if time.monotonic() >= deadline:
                    raise RuntimeError("剪贴板正被其他程序使用，请再试一次。")
            try:
                _backup_clipboard(duplicates)
                previous_sequence = _clipboard_sequence()
                previous_owner = _clipboard_owner()
            finally:
                _close_clipboard()

            if self._stopping.is_set():
                return None
            if _get_foreground() != foreground:
                raise RuntimeError("活动窗口已切换，请重新选中文字。")
            if _clipboard_sequence() != previous_sequence:
                raise RuntimeError("剪贴板内容刚刚发生变化，请再试一次。")
            _send_copy()
            return self._read_copy(window, source_process, previous_sequence, previous_owner, duplicates)
        finally:
            for fmt, handle in duplicates.items():
                _free_duplicate(fmt, handle)

    def _read_copy(self, window, source_process, previous_sequence, previous_owner, duplicates):
        deadline = time.monotonic() + _COPY_TIMEOUT
        message = _Message()
        while time.monotonic() < deadline:
            # The source app can synchronously notify this clipboard owner before copying.
            # Service those messages without consuming another hotkey from the queue.
            _peek_message(ctypes.byref(message), None, 0, 0, _PM_QS_SENDMESSAGE)
            changed = _clipboard_sequence() != previous_sequence or _clipboard_owner() != previous_owner
            if changed and _open_clipboard(window):
                try:
                    owner = _clipboard_owner()
                    if _clipboard_sequence() == previous_sequence and owner == previous_owner:
                        continue
                    if _window_process(owner) != source_process:
                        raise RuntimeError("复制期间有其他程序写入剪贴板，请再试一次。")
                    try:
                        if not _format_available(_CF_UNICODETEXT):
                            raise RuntimeError("当前应用没有复制出文字。请确认文字已选中并支持 Ctrl+C。")
                        text = _selection_text()
                        html = _selection_html()
                    finally:
                        _restore_clipboard(duplicates)
                finally:
                    _close_clipboard()
                return decode_cf_html(html, text) if html else RichText(text)
            time.sleep(_POLL_INTERVAL)
        raise RuntimeError("没有读到选中文字。请确认选区支持 Ctrl+C，或手动复制并粘贴。")
