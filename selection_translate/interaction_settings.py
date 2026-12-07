"""Persist global shortcuts and per-application popup preferences."""

import ctypes
import json
import os
import re
import tkinter as tk
from ctypes import wintypes
from dataclasses import dataclass
from pathlib import Path, PureWindowsPath
from tempfile import NamedTemporaryFile
from tkinter import filedialog



_MODIFIERS = {"Ctrl": 2, "Alt": 1, "Shift": 4, "Win": 8}
_KEY = re.compile(r"[A-Z0-9]|F(?:[1-9]|1[0-2])")
_EXE = re.compile(r'[^<>:"/\\|?*\x00-\x1f]+\.exe', re.IGNORECASE)


@dataclass(frozen=True, slots=True)
class Hotkey:
    modifiers: tuple[str, ...]
    key: str

    @property
    def label(self):
        return " + ".join((*self.modifiers, self.key))

    @property
    def flags(self):
        return 0x4000 | sum(_MODIFIERS[modifier] for modifier in self.modifiers)

    @property
    def vk(self):
        return ord(self.key) if len(self.key) == 1 else 0x6F + int(self.key[1:])

    @classmethod
    def parse(cls, value):
        if not isinstance(value, str):
            raise ValueError("请输入有效的快捷键。")
        *names, key = (part.strip().casefold() for part in value.split("+"))
        known = {modifier.casefold(): modifier for modifier in _MODIFIERS}
        if (any(name not in known for name in names) or len(set(names)) != len(names)
                or not set(names).intersection(("ctrl", "alt", "win")) or not _KEY.fullmatch(key.upper())):
            raise ValueError("快捷键需包含 Ctrl、Alt 或 Win，以及字母、数字或 F1–F12。")
        return cls(tuple(modifier for modifier in _MODIFIERS if modifier.casefold() in names), key.upper())


@dataclass(frozen=True, slots=True)
class InteractionSettings:
    selection: Hotkey = Hotkey(("Ctrl", "Alt"), "T")
    screenshot: Hotkey = Hotkey(("Ctrl", "Alt"), "O")
    shortcut_only: frozenset[str] = frozenset()


def _settings_path(path):
    return Path(path) if path is not None else (
        Path(os.getenv("LOCALAPPDATA") or Path.home() / "AppData" / "Local")
        / "HyMT-Translate" / "interaction-settings.json"
    )


def _application_names(values):
    return frozenset(value.strip().casefold() for value in values
                     if isinstance(value, str) and _EXE.fullmatch(value.strip()))


def load_interaction_settings(path=None):
    defaults = InteractionSettings()
    try:
        data = json.loads(_settings_path(path).read_text(encoding="utf-8"))
        selection = Hotkey.parse(data["selection"])
        screenshot = Hotkey.parse(data["screenshot"])
        if selection == screenshot:
            return defaults
        names = data.get("shortcut_only", [])
        return InteractionSettings(selection, screenshot, _application_names(names) if isinstance(names, list) else frozenset())
    except (OSError, KeyError, TypeError, ValueError, RecursionError):
        return defaults


def save_interaction_settings(settings, path=None):
    destination = _settings_path(path)
    destination.parent.mkdir(parents=True, exist_ok=True)
    data = {"selection": settings.selection.label, "screenshot": settings.screenshot.label,
            "shortcut_only": sorted(settings.shortcut_only)}
    temporary = None
    try:
        with NamedTemporaryFile(mode="w", encoding="utf-8", dir=destination.parent, delete=False) as stream:
            temporary = Path(stream.name)
            json.dump(data, stream, ensure_ascii=False, indent=2)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, destination)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def _bind(dll, name, result, *args):
    function = getattr(dll, name)
    function.restype = result
    function.argtypes = args
    return function


_user = ctypes.WinDLL("user32")
_kernel = ctypes.WinDLL("kernel32")
_process_id = _bind(_user, "GetWindowThreadProcessId", wintypes.DWORD, wintypes.HWND, ctypes.POINTER(wintypes.DWORD))
_open_process = _bind(_kernel, "OpenProcess", wintypes.HANDLE, wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
_query_image = _bind(_kernel, "QueryFullProcessImageNameW", wintypes.BOOL, wintypes.HANDLE, wintypes.DWORD,
                     wintypes.LPWSTR, ctypes.POINTER(wintypes.DWORD))
_close_handle = _bind(_kernel, "CloseHandle", wintypes.BOOL, wintypes.HANDLE)


def application_name(window):
    process_id = wintypes.DWORD()
    if not _process_id(window, ctypes.byref(process_id)):
        return ""
    handle = _open_process(0x1000, False, process_id.value)  # PROCESS_QUERY_LIMITED_INFORMATION
    if not handle:
        return ""
    try:
        image = ctypes.create_unicode_buffer(32768)
        length = wintypes.DWORD(len(image))
        if _query_image(handle, 0, image, ctypes.byref(length)):
            return PureWindowsPath(image.value).name.casefold()
        return ""
    finally:
        _close_handle(handle)


def open_interaction_dialog(app):
    ui, c, px = app.ui, app.colors, app._px
    window = tk.Toplevel(app.root, bg=c["base"])
    window.withdraw()
    window.title("快捷键与应用规则")
    window.transient(app.root)
    body = tk.Frame(window, bg=c["base"], padx=px(20), pady=px(16))
    body.pack(fill="both", expand=True)
    body.columnconfigure(1, weight=1)
    defaults = app.interaction
    keys = []
    fields = []
    for row, (label, value) in enumerate((("划词翻译", defaults.selection), ("截屏翻译", defaults.screenshot))):
        ui.label(body, label).grid(row=row, column=0, sticky="w", padx=(0, px(14)), pady=px(4))
        variable = tk.StringVar(window, value=value.label)
        keys.append(variable)
        field = tk.Entry(body, textvariable=variable, bg=c["surface"], fg=c["ink"],
                         insertbackground=c["ink"], font=(ui.font, 10), relief="flat", highlightthickness=1,
                         highlightbackground=c["border"], highlightcolor=c["accent"])
        field.grid(row=row, column=1, sticky="ew", ipady=px(4), pady=px(4))
        fields.append(field)
    ui.label(body, "例如 Ctrl + Alt + F8", size=9, color=c["muted"]).grid(
        row=2, column=1, sticky="w", pady=(0, px(14)),
    )

    ui.label(body, "仅使用快捷键的应用", bold=True).grid(row=3, column=0, columnspan=2, sticky="w")
    ui.label(body, "这些应用划词后不弹出图标。每行填写一个 .exe 文件名。", size=9,
             color=c["muted"]).grid(row=4, column=0, columnspan=2, sticky="w", pady=(px(4), px(7)))
    applications = tk.Text(body, width=43, height=4, bg=c["surface"], fg=c["ink"],
                           insertbackground=c["ink"], font=(ui.font, 10), relief="flat", highlightthickness=1,
                           highlightbackground=c["border"], highlightcolor=c["accent"], padx=px(5), pady=px(4))
    applications.grid(row=5, column=0, columnspan=2, sticky="nsew")
    applications.insert("1.0", "\n".join(sorted(defaults.shortcut_only)))
    body.rowconfigure(5, weight=1)

    def add_application():
        files = filedialog.askopenfilenames(parent=window, title="选择应用程序", filetypes=[("应用程序", "*.exe")])
        if files:
            existing = applications.get("1.0", "end-1c").strip()
            names = "\n".join(PureWindowsPath(file).name for file in files)
            applications.insert("end", ("\n" if existing else "") + names)

    status = ui.label(body, "", size=9, color=c["error"])
    status.grid(row=7, column=0, columnspan=2, sticky="w", pady=(px(7), 0))

    def save():
        try:
            selection, screenshot = (Hotkey.parse(variable.get()) for variable in keys)
            if selection == screenshot:
                raise ValueError("划词翻译和截屏翻译需要使用不同的快捷键。")
            lines = {line.strip().casefold() for line in applications.get("1.0", "end-1c").splitlines() if line.strip()}
            names = _application_names(lines)
            if names != lines:
                raise ValueError("应用规则中请填写 .exe 文件名，例如 msedge.exe。")
            app.apply_interaction(InteractionSettings(selection, screenshot, names))
        except (ValueError, OSError, RuntimeError) as error:
            status.configure(text=str(error))
        else:
            window.destroy()

    actions = tk.Frame(body, bg=c["base"])
    actions.grid(row=6, column=0, columnspan=2, sticky="ew", pady=(px(11), 0))
    ui.button(actions, "浏览应用…", add_application, primary=False, compact=True).pack(side="left")
    ui.button(actions, "保存", save, compact=True).pack(side="right")
    ui.button(actions, "取消", window.destroy, primary=False, compact=True).pack(side="right", padx=px(7))
    window.bind("<Escape>", lambda _event: window.destroy())
    window.update_idletasks()
    width, height = window.winfo_reqwidth(), window.winfo_reqheight()
    left = app.root.winfo_rootx() + (app.root.winfo_width() - width) // 2
    top = app.root.winfo_rooty() + (app.root.winfo_height() - height) // 2
    window.geometry(f"{width}x{height}+{left}+{top}")
    window.minsize(width, height)
    window.deiconify()
    window.wait_visibility()
    ui.decorate(window)
    window.grab_set()
    fields[0].focus_set()
