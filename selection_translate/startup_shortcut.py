"""Read and write Windows startup shortcuts with the Shell Link API."""

import ctypes
import os
import tempfile
import uuid
from contextlib import contextmanager
from ctypes import wintypes
from pathlib import Path


_PTR = ctypes.c_void_p
_HRESULT = ctypes.c_long
_FOLDERID_STARTUP = "b97d20bb-f46a-4c97-ba10-5e3608430854"
_CLSID_SHELL_LINK = "00021401-0000-0000-c000-000000000046"
_IID_SHELL_LINK_W = "000214f9-0000-0000-c000-000000000046"
_IID_PERSIST_FILE = "0000010b-0000-0000-c000-000000000046"
_KF_FLAG_DONT_VERIFY = 0x4000
_RPC_E_CHANGED_MODE = 0x80010106
_COINIT_APARTMENT_THREADED = 2
_CLSCTX_INPROC_SERVER = 1
_SLGP_RAWPATH = 4
_MAX_COMMAND_CHARS = 32768


def _bind(library, name, result, *arguments):
    function = getattr(library, name)
    function.restype = result
    function.argtypes = arguments
    return function


_ole = ctypes.WinDLL("ole32")
_shell = ctypes.WinDLL("shell32")
_co_init = _bind(_ole, "CoInitializeEx", _HRESULT, _PTR, wintypes.DWORD)
_co_uninit = _bind(_ole, "CoUninitialize", None)
_co_create = _bind(_ole, "CoCreateInstance", _HRESULT, _PTR, _PTR, wintypes.DWORD, _PTR, ctypes.POINTER(_PTR))
_co_free = _bind(_ole, "CoTaskMemFree", None, _PTR)
_known_folder_path = _bind(
    _shell, "SHGetKnownFolderPath", _HRESULT, _PTR, wintypes.DWORD, wintypes.HANDLE, ctypes.POINTER(_PTR),
)


def _guid(value):
    return (ctypes.c_ubyte * 16).from_buffer_copy(uuid.UUID(value).bytes_le)


def _check(status, action):
    if status < 0:
        raise OSError(f"{action} (HRESULT 0x{status & 0xFFFFFFFF:08X})")


def _call(pointer, slot, result, *arguments):
    table = ctypes.cast(pointer, ctypes.POINTER(ctypes.POINTER(_PTR))).contents
    argument_types = (argument[0] for argument in arguments)
    values = (argument[1] for argument in arguments)
    method = ctypes.WINFUNCTYPE(result, _PTR, *argument_types)(table[slot])
    return method(pointer, *values)


@contextmanager
def _shell_link():
    status = _co_init(None, _COINIT_APARTMENT_THREADED)
    if (status & 0xFFFFFFFF) != _RPC_E_CHANGED_MODE:
        _check(status, "初始化 Windows 快捷方式接口失败")

    link, persist = _PTR(), _PTR()
    try:
        _check(
            _co_create(_guid(_CLSID_SHELL_LINK), None, _CLSCTX_INPROC_SERVER,
                       _guid(_IID_SHELL_LINK_W), ctypes.byref(link)),
            "创建 Windows 快捷方式对象失败",
        )
        _check(
            _call(link, 0, _HRESULT, (_PTR, _guid(_IID_PERSIST_FILE)),
                  (ctypes.POINTER(_PTR), ctypes.byref(persist))),  # IUnknown::QueryInterface
            "打开 Windows 快捷方式文件接口失败",
        )
        yield link, persist
    finally:
        if persist:
            _call(persist, 2, wintypes.ULONG)  # IUnknown::Release
        if link:
            _call(link, 2, wintypes.ULONG)
        if status >= 0:
            _co_uninit()


def get_startup_folder() -> Path:
    """Return the current user's Startup known folder, including any redirection."""
    value = _PTR()
    try:
        _check(
            _known_folder_path(_guid(_FOLDERID_STARTUP), _KF_FLAG_DONT_VERIFY, None, ctypes.byref(value)),
            "查找 Windows 启动文件夹失败",
        )
        return Path(ctypes.wstring_at(value))
    finally:
        _co_free(value)


def read_shortcut(path) -> tuple[str, str]:
    """Read a shortcut's target and arguments without resolving or launching it."""
    target = ctypes.create_unicode_buffer(_MAX_COMMAND_CHARS)
    arguments = ctypes.create_unicode_buffer(_MAX_COMMAND_CHARS)
    with _shell_link() as (link, persist):
        _check(
            _call(persist, 5, _HRESULT, (wintypes.LPCWSTR, str(Path(path).absolute())), (wintypes.DWORD, 0)),
            "打开 Windows 快捷方式失败",
        )  # IPersistFile::Load
        _check(
            _call(link, 3, _HRESULT, (wintypes.LPWSTR, target), (ctypes.c_int, len(target)),
                  (_PTR, None), (wintypes.DWORD, _SLGP_RAWPATH)),
            "读取 Windows 快捷方式目标失败",
        )  # IShellLinkW::GetPath
        _check(
            _call(link, 10, _HRESULT, (wintypes.LPWSTR, arguments), (ctypes.c_int, len(arguments))),
            "读取 Windows 快捷方式参数失败",
        )  # IShellLinkW::GetArguments
    return target.value, arguments.value


def write_shortcut(path, executable, arguments: str):
    """Publish a complete shortcut in one replacement within its destination folder."""
    path = Path(path).absolute()
    executable = Path(executable).absolute()
    path.parent.mkdir(parents=True, exist_ok=True)
    descriptor, temporary = tempfile.mkstemp(prefix=".hymt-startup-", suffix=".tmp", dir=path.parent)
    try:
        os.close(descriptor)
        with _shell_link() as (link, persist):
            for slot, value in (
                (20, str(executable)),  # IShellLinkW::SetPath
                (11, arguments),  # IShellLinkW::SetArguments
                (9, str(executable.parent)),  # IShellLinkW::SetWorkingDirectory
                (7, "登录 Windows 后在通知区域运行划词翻译"),  # IShellLinkW::SetDescription
            ):
                _check(_call(link, slot, _HRESULT, (wintypes.LPCWSTR, value)), "配置 Windows 快捷方式失败")
            _check(
                _call(persist, 6, _HRESULT, (wintypes.LPCWSTR, temporary), (wintypes.BOOL, False)),
                "保存 Windows 快捷方式失败",
            )  # IPersistFile::Save
        os.replace(temporary, path)
    finally:
        Path(temporary).unlink(missing_ok=True)
