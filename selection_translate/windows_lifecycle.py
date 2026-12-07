"""Register per-user logon startup and coordinate desktop app instances."""

import ctypes
import sys
import winreg
from ctypes import wintypes
from pathlib import Path

from startup_shortcut import get_startup_folder, read_shortcut, write_shortcut


_RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
_STARTUP_NAME = "HyMT-Translate"
_STARTUP_LINK = "划词翻译.lnk"
_APPROVED = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved"
_TOKEN_QUERY = 0x0008
_TOKEN_USER = 1
_WAIT_OBJECT_0 = 0
_WAIT_ABANDONED = 0x80
_WAIT_TIMEOUT = 0x102


def _bind(library, name, result_type, *argument_types):
    function = getattr(library, name)
    function.restype = result_type
    function.argtypes = argument_types
    return function


_kernel = ctypes.WinDLL("kernel32", use_last_error=True)
_advapi = ctypes.WinDLL("advapi32", use_last_error=True)
_current_process = _bind(_kernel, "GetCurrentProcess", wintypes.HANDLE)
_close_handle = _bind(_kernel, "CloseHandle", wintypes.BOOL, wintypes.HANDLE)
_local_free = _bind(_kernel, "LocalFree", wintypes.HANDLE, wintypes.HANDLE)
_create_mutex = _bind(
    _kernel, "CreateMutexW", wintypes.HANDLE,
    wintypes.LPVOID, wintypes.BOOL, wintypes.LPCWSTR,
)
_release_mutex = _bind(_kernel, "ReleaseMutex", wintypes.BOOL, wintypes.HANDLE)
_create_event = _bind(
    _kernel, "CreateEventW", wintypes.HANDLE,
    wintypes.LPVOID, wintypes.BOOL, wintypes.BOOL, wintypes.LPCWSTR,
)
_set_event = _bind(_kernel, "SetEvent", wintypes.BOOL, wintypes.HANDLE)
_wait = _bind(_kernel, "WaitForSingleObject", wintypes.DWORD, wintypes.HANDLE, wintypes.DWORD)
_open_process_token = _bind(
    _advapi, "OpenProcessToken", wintypes.BOOL,
    wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE),
)
_get_token_information = _bind(
    _advapi, "GetTokenInformation", wintypes.BOOL,
    wintypes.HANDLE, ctypes.c_int, wintypes.LPVOID, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD),
)
_sid_to_string = _bind(
    _advapi, "ConvertSidToStringSidW", wintypes.BOOL,
    wintypes.LPVOID, ctypes.POINTER(wintypes.LPWSTR),
)


def _user_sid():
    token = wintypes.HANDLE()
    if not _open_process_token(_current_process(), _TOKEN_QUERY, ctypes.byref(token)):
        raise ctypes.WinError(ctypes.get_last_error())

    try:
        size = wintypes.DWORD()
        _get_token_information(token, _TOKEN_USER, None, 0, ctypes.byref(size))
        if not size.value:
            raise ctypes.WinError(ctypes.get_last_error())
        data = ctypes.create_string_buffer(size.value)
        if not _get_token_information(token, _TOKEN_USER, data, size.value, ctypes.byref(size)):
            raise ctypes.WinError(ctypes.get_last_error())
        # TOKEN_USER starts with SID_AND_ATTRIBUTES, whose first field is the SID pointer.
        sid = ctypes.cast(data, ctypes.POINTER(wintypes.LPVOID))[0]
        string = wintypes.LPWSTR()
        if not _sid_to_string(sid, ctypes.byref(string)):
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            return string.value
        finally:
            _local_free(ctypes.cast(string, wintypes.HANDLE))
    finally:
        _close_handle(token)


class StartupRegistration:
    """Manage this copy's shortcut in the current user's Startup folder."""

    def __init__(self, executable=None, script=None):
        if executable is None:
            executable = Path(sys.executable)
            if script is None and not getattr(sys, "frozen", False):
                script = Path(__file__).with_name("app.py")
        self.executable = Path(executable).resolve()
        self.script = Path(script).resolve() if script is not None else None
        if self.script is not None and self.executable.name.lower() == "python.exe":
            windowless = self.executable.with_name("pythonw.exe")
            if windowless.is_file():
                self.executable = windowless

        self.arguments = f'"{self.script}" --background' if self.script is not None else "--background"
        self.command = f'"{self.executable}" {self.arguments}'

    @property
    def _shortcut(self):
        return get_startup_folder() / _STARTUP_LINK

    @staticmethod
    def _read_value(key_path, name):
        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key_path, 0, winreg.KEY_QUERY_VALUE) as key:
                return winreg.QueryValueEx(key, name)[0]
        except FileNotFoundError:
            return None

    @staticmethod
    def _delete_value(key_path, name):
        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key_path, 0, winreg.KEY_SET_VALUE) as key:
                winreg.DeleteValue(key, name)
        except FileNotFoundError:
            pass

    @classmethod
    def _disabled_by_windows(cls, group, name):
        # Explorer uses an odd state byte for disabled entries. Missing approval means enabled.
        value = cls._read_value(f"{_APPROVED}\\{group}", name)
        return isinstance(value, bytes) and len(value) >= 4 and bool(value[0] & 1)

    def _matches(self, target, arguments):
        return Path(target) == self.executable and arguments.casefold() == self.arguments.casefold()

    @staticmethod
    def _is_packaged_app(target, arguments):
        path = Path(target)
        return path.is_absolute() and path.name.casefold() == "hymt-translate.exe" and arguments == "--background"

    def _read_shortcut(self, path):
        return read_shortcut(path) if path.is_file() else ("", "")

    def _matches_legacy(self, *, any_packaged_copy=False):
        value = self._read_value(_RUN_KEY, _STARTUP_NAME)
        if not isinstance(value, str):
            return False
        if value.casefold() == self.command.casefold():
            return True
        if any_packaged_copy and value.startswith('"'):
            target, separator, args = value[1:].partition('" ')
            return bool(separator) and self._is_packaged_app(target, args)
        return False

    def enabled(self):
        shortcut = self._shortcut
        return (self._matches(*self._read_shortcut(shortcut))
                and not self._disabled_by_windows("StartupFolder", _STARTUP_LINK))

    def migrate_legacy(self, *, installed=False):
        shortcut = self._shortcut
        target, arguments = self._read_shortcut(shortcut)
        legacy = self._matches_legacy(any_packaged_copy=installed)
        if target:
            if not self._matches(target, arguments):
                if not installed or not self._is_packaged_app(target, arguments):
                    return
                write_shortcut(shortcut, self.executable, self.arguments)
        elif legacy and not self._disabled_by_windows("Run", _STARTUP_NAME):
            write_shortcut(shortcut, self.executable, self.arguments)
        else:
            return
        if legacy:
            self._delete_value(_RUN_KEY, _STARTUP_NAME)

    def set_enabled(self, enabled):
        shortcut = self._shortcut
        target, arguments = self._read_shortcut(shortcut)
        if enabled:
            if not self.executable.is_file() or (self.script is not None and not self.script.is_file()):
                raise FileNotFoundError("找不到用于开机启动的程序文件。")
            if shortcut.exists() and not (self._matches(target, arguments)
                                          or self._is_packaged_app(target, arguments)):
                raise OSError("启动文件夹中已有同名快捷方式。")
            if not self._matches(target, arguments):
                write_shortcut(shortcut, self.executable, self.arguments)
            if self._disabled_by_windows("StartupFolder", _STARTUP_LINK):
                self._delete_value(f"{_APPROVED}\\StartupFolder", _STARTUP_LINK)
            if not self.enabled():
                raise OSError("未能验证开机启动设置。")
        elif self._matches(target, arguments):
            shortcut.unlink(missing_ok=True)
        if self._matches_legacy(any_packaged_copy=enabled):
            self._delete_value(_RUN_KEY, _STARTUP_NAME)


class SingleInstance:
    """Keep one instance per Windows user and session, with a show-window signal."""

    def __init__(self):
        namespace = f"Local\\HyMT-Translate.{_user_sid()}"
        self.is_primary = False
        self._mutex = None
        self._show = _create_event(None, False, False, f"{namespace}.Show")
        if not self._show:
            raise ctypes.WinError(ctypes.get_last_error())

        try:
            self._mutex = _create_mutex(None, False, f"{namespace}.Instance")
            if not self._mutex:
                raise ctypes.WinError(ctypes.get_last_error())
            wait = _wait(self._mutex, 0)
            if wait in (_WAIT_OBJECT_0, _WAIT_ABANDONED):
                self.is_primary = True
            elif wait != _WAIT_TIMEOUT:
                raise ctypes.WinError(ctypes.get_last_error())
        except BaseException:
            self.close()
            raise

    def notify(self):
        """Ask the primary process to show its main window."""
        if self._show and not _set_event(self._show):
            raise ctypes.WinError(ctypes.get_last_error())

    def consume_show(self):
        """Read and reset the show request without blocking the UI thread."""
        return bool(self.is_primary and self._show and _wait(self._show, 0) == _WAIT_OBJECT_0)

    def close(self):
        """Release the instance from the same thread that acquired it."""
        if self._mutex:
            if self.is_primary:
                _release_mutex(self._mutex)
            _close_handle(self._mutex)
            self._mutex = None
        if self._show:
            _close_handle(self._show)
            self._show = None
        self.is_primary = False
